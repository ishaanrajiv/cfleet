// Tokenize separators outside quotes. A shell expansion or an unrecognized
// executable is enough uncertainty to keep a graphics slot reserved.
pub fn compile_only(s: &str) -> bool {
    if ["$(", "`", "<(", ">("].iter().any(|op| s.contains(op)) {
        return false;
    }
    let Some(commands) = commands(s) else {
        return false;
    };
    let mut build = false;
    for words in &commands {
        let w = program(words);
        let Some(tool) = w.first() else { continue };
        if (tool == "swift" && w.get(1).is_some_and(|x| x == "build"))
            || (tool == "xcodebuild" && !w.iter().any(|a| a.starts_with("test")))
        {
            build = true;
        } else if !trivial(tool) {
            return false;
        }
    }
    build
}
/// The programs a command runs, such as `cargo test` or `scripts/render`. Of
/// their arguments only what says which program it is: the ledger keeps this.
pub fn kind(s: &str) -> String {
    let mut found: Vec<String> = vec![];
    for words in commands(&s.replace("{threads}", "1")).unwrap_or_default() {
        let name = match program(&words) {
            [sh, c, line, ..]
                if c.starts_with('-')
                    && c.ends_with('c')
                    && matches!(base(sh), "sh" | "bash" | "zsh") =>
            {
                kind(line)
            }
            w => name(w),
        };
        if !name.is_empty() && !found.contains(&name) && found.len() < 3 {
            found.push(name)
        }
    }
    found.join(" + ")
}
fn base(tool: &str) -> &str {
    tool.rsplit('/').next().unwrap_or(tool)
}
fn name(w: &[String]) -> String {
    let Some(tool) = w.first() else {
        return String::new();
    };
    let plain = |s: &&String| {
        s.len() <= 60
            && s.starts_with(|c: char| c.is_ascii_alphabetic() || "./~_".contains(c))
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"~._/+-".contains(&b))
    };
    // Where a file is differs between machines. A project's folders do not.
    let short = |s: &str| {
        if s.starts_with(['/', '~']) {
            base(s).to_owned()
        } else {
            s.trim_start_matches("./").to_owned()
        }
    };
    if trivial(tool) || !plain(&tool) {
        return String::new();
    }
    let first = short(tool);
    let next = w[1..].iter().find(|s| !s.starts_with('-')).filter(plain);
    match (base(&first), next) {
        ("sh" | "bash" | "zsh" | "node" | "ruby" | "perl", Some(script)) => short(script),
        (python, Some(script)) if python.starts_with("python") => short(script),
        (
            "swift" | "cargo" | "go" | "dotnet" | "xcodebuild" | "npm" | "pnpm" | "yarn" | "bun"
            | "uv" | "make" | "just" | "docker" | "gradlew" | "gradle" | "bazel" | "zig",
            Some(verb),
        ) => format!("{first} {}", short(verb)),
        _ => first,
    }
}
/// The words of each command in a line. None if it isn't plain enough to tell.
fn commands(s: &str) -> Option<Vec<Vec<String>>> {
    let mut quote = None;
    let mut escape = false;
    let mut text = String::new();
    for c in s.chars() {
        if escape {
            escape = false;
        } else if c == '\\' && quote != Some('\'') {
            escape = true
        } else if quote == Some(c) {
            quote = None
        } else if quote.is_none() {
            if matches!(c, '\'' | '"') {
                quote = Some(c)
            } else if ";&|\n(){}".contains(c)
                && !(c == '&' && (text.ends_with('>') || text.ends_with('<')))
            {
                text.push('\0');
                continue;
            }
        }
        text.push(c)
    }
    if quote.is_some() || escape {
        return None;
    }
    text.split('\0').map(shlex::split).collect()
}
/// Without what only says how the program runs.
fn program(words: &[String]) -> &[String] {
    let mut w = words;
    while w.first().is_some_and(|s| {
        matches!(s.as_str(), "nice" | "time" | "!")
            || s.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric())
            })
    }) {
        w = &w[1..]
    }
    if let [perl, e, alarm, ..] = w
        && perl == "perl"
        && e == "-e"
        && alarm.starts_with("alarm ")
        && alarm.ends_with("exec @ARGV")
    {
        w = &w[3..]
    }
    w
}
/// Programs that take no time worth speaking of.
fn trivial(tool: &str) -> bool {
    matches!(
        tool,
        "cd" | "mkdir"
            | "rm"
            | "cp"
            | "mv"
            | "ls"
            | "cat"
            | "echo"
            | "printf"
            | "grep"
            | "egrep"
            | "tail"
            | "head"
            | "sort"
            | "uniq"
            | "cut"
            | "tr"
            | "wc"
            | "sed"
            | "tee"
            | "true"
            | "false"
            | "exit"
            | "export"
            | "set"
            | "date"
            | "touch"
            | "test"
            | "["
            | "[["
    )
}
/// Work that must not pass as a quick look, which takes no slot and goes on
/// while the owner has the machine.
pub fn heavy(s: &str) -> bool {
    use std::sync::LazyLock;
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"\b(swift|cargo|go|dotnet) +(build|test|run|bench)\b|\bswiftc\b|\bxcodebuild\b",
            r"|\b[Bb]lender\b|\bffmpeg\b|\.build/|(^|[;&|(] *)(make|ninja|bazel|gradle|\./gradlew)( |$)"
        ))
        .unwrap()
    });
    RE.is_match(s)
}
#[cfg(test)]
mod tests {
    #[test]
    fn recognizes_compile_pipelines() {
        for text in [
            "nice swift build 2>&1 | grep 'error|Build'",
            "X=1 xcodebuild build && echo ok",
            "cd src; swift build",
        ] {
            assert!(super::compile_only(text), "{text}");
        }
        for text in [
            "swift build; ./render",
            "swift test",
            "xcodebuild test",
            "swift build && echo $(run)",
            "swift build | grep 'open",
        ] {
            assert!(!super::compile_only(text), "{text}");
        }
    }
    #[test]
    fn kinds_name_the_program_and_no_more() {
        for (text, kind) in [
            ("cargo test --locked -j {threads}", "cargo test"),
            ("X=1 nice cargo build 2>&1 | tail -3", "cargo build"),
            ("cd a && swift build -c release", "swift build"),
            (
                "swift build && .build/release/bot 40",
                "swift build + .build/release/bot",
            ),
            ("zsh scripts/test --fast Secret", "scripts/test"),
            ("python3 -u tools/fit.py --key abc", "tools/fit.py"),
            (
                "/opt/homebrew/bin/ffmpeg -i 'my film.mov' out/a.mp4",
                "ffmpeg",
            ),
            ("sh -c 'cd x; ./render 3'", "render"),
            ("echo hi; true", ""),
            ("$TOOL run", ""),
            ("unfinished 'quote", ""),
        ] {
            assert_eq!(super::kind(text), kind, "{text}");
        }
    }
    #[test]
    fn quick_looks_are_not_builds() {
        for text in ["cargo test", "cd x && make -j4", "nice swift build", "make"] {
            assert!(super::heavy(text), "{text}");
        }
        for text in [
            "tail -n 20 out/make.log",
            "ls target",
            "grep cargo log",
            "cat Makefile",
        ] {
            assert!(!super::heavy(text), "{text}");
        }
    }
}
