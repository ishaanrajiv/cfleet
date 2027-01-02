use crate::*;

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("–")
}
fn seconds(ms: &Value) -> String {
    ms.as_u64()
        .map(|n| format!("{}s", n.div_ceil(1000)))
        .unwrap_or_else(|| "unknown".into())
}
pub fn present(data: &Value) -> bool {
    if let Some(rows) = data["machines"].as_array() {
        if data.get("goes").is_some() {
            if let Some(n) = data["goes"].as_str() {
                println!("Would start on {n} now")
            } else if rows.iter().any(|m| m["can"] == true) {
                println!("Waiting for capacity")
            } else {
                println!("No eligible machine")
            }
            if rows.iter().any(|m| m["can"] == true) {
                println!(
                    "From the queue alone. `cfleet doctor` also asks the machines, for example about battery."
                )
            }
            for row in rows {
                let name = text(&row["name"]);
                if row["can"] != true {
                    println!("  {name:<16} {}", text(&row["why"]));
                    continue;
                }
                let typical = row["usual"]
                    .as_u64()
                    .map(|v| format!(" • typical run {v}s"))
                    .unwrap_or_default();
                let finish = row["finish"]
                    .as_u64()
                    .map(|v| {
                        let basis = match row["basis"].as_str() {
                            Some("measured") => "measured there",
                            Some("scaled") => "scaled from another machine",
                            _ => "a rough guess from similar work",
                        };
                        format!(" • done in about {v}s ({basis})")
                    })
                    .unwrap_or_default();
                let avoid = if row["avoid_until"].is_number() {
                    " • avoided"
                } else {
                    ""
                };
                println!(
                    "  {name:<16} estimated wait {}s{typical}{finish}{avoid}",
                    row["wait"]
                );
            }
        } else {
            for m in rows {
                let name = text(&m["name"]);
                let state = if m["enabled"] == false {
                    "disabled"
                } else if m["on"] == false {
                    "offline"
                } else if m["mine"].is_object() {
                    "reserved"
                } else if m["preferred"] == true {
                    "preferred"
                } else {
                    "enabled"
                };
                println!(
                    "{name:<16} {:<6} {state:<10} {}/{} threads   {} running   {} waiting",
                    text(&m["os"]),
                    m["threads"],
                    m["capacity"],
                    m["running"],
                    m["queued"]
                );
                if let Some(why) = m["problem"].as_str() {
                    println!("  {why}")
                }
                if let (Some(busy), Some(cores), Some(memory)) = (
                    m["cores_used"].as_f64(),
                    m["cores"].as_u64(),
                    m["memory_used"].as_u64(),
                ) {
                    println!(
                        "  {busy:.1}/{cores} cores busy   {} MiB memory used",
                        memory / 1048576
                    );
                }
            }
            let jobs = data["jobs"].as_array().unwrap();
            if jobs.is_empty() {
                println!("Nothing running or waiting")
            }
            for j in jobs {
                let eta = if let Some(n) = j["elapsed_ms"].as_u64() {
                    let mut t = format!("running for {}", seconds(&j["elapsed_ms"]));
                    if let Some(usual) = j["usual_ms"].as_u64() {
                        if n < usual {
                            t.push_str(&format!(" • about {}s left", (usual - n).div_ceil(1000)))
                        } else {
                            t.push_str(" • longer than usual")
                        }
                    }
                    t
                } else {
                    format!("starts in about {}", seconds(&j["wait_ms"]))
                };
                let who = j["who"]
                    .as_str()
                    .map(|w| format!(" • {w}"))
                    .unwrap_or_default();
                println!(
                    "  {}/{}   {}   {eta}{who}{}",
                    text(&j["project"]),
                    text(&j["lane"]),
                    text(&j["machine"]),
                    if j["grant"].is_string() {
                        format!(" (allowed by the owner: {})", text(&j["allowed"]))
                    } else {
                        String::new()
                    },
                );
            }
        }
        return true;
    }
    if let Some(rows) = data["failed"].as_array() {
        for r in rows {
            let output = text(&r["output"]);
            println!(
                "{}  {}/{}   {}   {} (exit {})",
                text(&r["id"]),
                text(&r["project"]),
                text(&r["lane"]),
                text(&r["machine"]),
                text(&r["how"]),
                r["code"]
            );
            if let Some(last) = output.lines().rev().find(|l| !l.trim().is_empty()) {
                println!("  {}", last.chars().take(160).collect::<String>())
            }
        }
        if rows.is_empty() {
            println!("No failed job's output is kept")
        } else {
            println!("All of one: cfleet failed <id>")
        }
        return true;
    }
    if let Some(count) = data["attempts"].as_u64() {
        println!(
            "{count} job{}   {} waiting   {} running",
            if count == 1 { "" } else { "s" },
            seconds(&data["wait_ms"]),
            seconds(&data["run_ms"])
        );
        if let Some(rows) = data["jobs"].as_array() {
            for r in rows {
                println!(
                    "  {}  {}/{}   {}   {} (exit {})",
                    text(&r["machine"]),
                    text(&r["project"]),
                    text(&r["lane"]),
                    seconds(&r["run_ms"]),
                    text(&r["how"]),
                    r["code"]
                );
            }
        }
        for key in ["ends", "files", "reasons", "repeats"] {
            if !data[key].is_null() {
                println!("{key}  {}", data[key])
            }
        }
        return true;
    }
    false
}
pub fn aggregate(rows: &[Record]) -> Value {
    let mut groups = Map::new();
    let mut endings = Map::new();
    let mut calls = Map::<_, &Record>::new();
    let mut repeats = Map::new();
    let mut sorted = rows.iter().collect::<Vec<_>>();
    sorted.sort_by_key(|r| r.job.queued);
    for r in sorted {
        let machine = r.job.machine.as_deref().unwrap_or("unknown");
        let group = groups
            .entry((machine, r.job.project.as_str()))
            .or_insert_with(Vec::new);
        group.push(r);
        let entry = endings.entry((machine, r.how.as_str())).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += r.run_ms;
        if !r.job.files.is_empty()
            && !r.job.quick
            && matches!(r.how.as_str(), "passed" | "failed")
            && let Some(previous) =
                calls.insert((&r.job.project, &r.job.files, &r.job.fingerprint), r)
        {
            let kind = if r.job.queued < previous.ended {
                "overlap"
            } else if previous.code == 0 {
                "after_success"
            } else {
                "after_failure"
            };
            let e = repeats.entry(kind).or_insert((0, 0));
            e.0 += 1;
            e.1 += r.run_ms;
        }
    }
    let by_project=groups.into_iter().map(|((machine,project),rows)|{
        let mut sending=rows.iter().map(|r|r.send_ms).collect::<Vec<_>>();sending.sort_unstable();
        let mut waits=rows.iter().map(|r|r.job.started.unwrap_or(r.ended).saturating_sub(r.job.attempt_queued.max(r.job.queued))).collect::<Vec<_>>();waits.sort_unstable();
        let n=rows.len();
        json!({"machine":machine,"project":project,"jobs":n,"sent_bytes":rows.iter().map(|r|r.sent_bytes).sum::<u64>(),
        "send_ms":sending.iter().sum::<u64>(),"send_p90_ms":sending[n*9/10],"fetch_ms":rows.iter().map(|r|r.fetch_ms).sum::<u64>(),
        "wait_p50_ms":waits[n/2],"wait_p90_ms":waits[n*9/10],"cpu_ms":rows.iter().map(|r|r.cpu_ms).sum::<u64>(),
        "peak_mb":rows.iter().map(|r|r.peak_mb).max(),"run_ms":rows.iter().map(|r|r.run_ms).sum::<u64>()})
    }).collect::<Vec<_>>();
    let outcomes:Vec<_>=endings.into_iter().map(|((machine,how),(jobs,ran))|json!({"machine":machine,"how":how,"jobs":jobs,"run_ms":ran})).collect();
    let again: Map<_, _> = repeats
        .into_iter()
        .map(|(k, (n, t))| (k, json!({"jobs":n,"run_ms":t})))
        .collect();
    json!({"by_project":by_project,"outcomes":outcomes,"again":again})
}
