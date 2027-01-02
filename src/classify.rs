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
/// The programs a command runs, such as `cargo test` or `scripts/render`. The
/// ledger keeps this, and a command may hold secrets. So it names only what is
/// surely a program, and of the arguments only a script or a known verb.
pub fn kind(s: &str) -> String {
    let mut found: Vec<String> = vec![];
    let line = certain(&s.replace("{threads}", "1"));
    for words in line.and_then(|s| commands(&s)).unwrap_or_default() {
        let mut words = &words[..];
        while words.first().is_some_and(|w| {
            matches!(
                w.as_str(),
                "if" | "then" | "elif" | "else" | "while" | "until" | "do"
            )
        }) {
            words = &words[1..]
        }
        let name = match program(words) {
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
/// The line without its comments, up to the first text that it feeds to a
/// program. None where splitting it could take a value for a program: inside
/// an expansion, a list, a pattern or a condition.
fn certain(s: &str) -> Option<String> {
    let mut quote = None;
    let mut escape = false;
    let mut comment = false;
    let mut text = String::new();
    let mut bare = String::new();
    for (i, c) in s.char_indices() {
        let rest = &s[i..];
        if comment {
            if c != '\n' {
                continue;
            }
            comment = false
        }
        if escape {
            escape = false
        } else if c == '\\' && quote != Some('\'') {
            escape = true
        } else if quote == Some(c) {
            quote = None
        } else if quote != Some('\'') {
            let expands = ["$(", "${", "$'", "$\"", "$[", "`"];
            if expands.iter().any(|x| rest.starts_with(x)) {
                return None;
            }
            if quote.is_none() {
                let word = text.ends_with(|c: char| c.is_whitespace() || ";&|()".contains(c));
                if c == '#' && (word || text.is_empty()) {
                    comment = true;
                    continue;
                }
                if rest.starts_with("<<") {
                    break;
                }
                let group = c == '(' && !(word || text.is_empty());
                let odd = ["((", "[[", "<(", ">("].iter().any(|x| rest.starts_with(x));
                if group || odd || "{}".contains(c) {
                    return None;
                }
                if matches!(c, '\'' | '"') {
                    quote = Some(c)
                }
                bare.push(c)
            }
        }
        text.push(c)
    }
    let cases = |w: &str| matches!(w, "case" | "esac" | "select" | "function" | "coproc");
    (!bare.split(|c: char| !c.is_alphanumeric()).any(cases)).then_some(text)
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
    if trivial(tool) || matches!(tool.as_str(), "for" | "done" | "fi") || !plain(&tool) {
        return String::new();
    }
    let first = short(tool);
    // The script comes first, or after switches that surely take no value.
    let script = |switches: &str| {
        let switch = |s: &&String| {
            s.strip_prefix('-')
                .is_some_and(|s| !s.is_empty() && s.chars().all(|c| switches.contains(c)))
        };
        let next = w[1..].iter().find(|s| !switch(s)).filter(plain);
        next.map_or(first.clone(), |s| short(s))
    };
    match base(&first) {
        "sh" | "bash" | "zsh" => script("euxlv"),
        "node" | "ruby" | "perl" => script("w"),
        python
            if python
                .strip_prefix("python")
                .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.')) =>
        {
            script("uBEIOsm")
        }
        "swift" | "cargo" | "go" | "dotnet" | "xcodebuild" | "npm" | "pnpm" | "yarn" | "bun"
        | "uv" | "make" | "just" | "docker" | "gradlew" | "gradle" | "bazel" | "zig" => {
            match w[1..].iter().find(|s| verb(s)) {
                Some(verb) => format!("{first} {verb}"),
                None => first,
            }
        }
        _ => first,
    }
}
/// What build tools are told to do. Any other argument could be anything.
fn verb(s: &str) -> bool {
    matches!(
        s,
        "all"
            | "analyze"
            | "archive"
            | "bench"
            | "build"
            | "check"
            | "ci"
            | "clean"
            | "clippy"
            | "compile"
            | "compose"
            | "doc"
            | "exec"
            | "fmt"
            | "format"
            | "generate"
            | "install"
            | "lint"
            | "nextest"
            | "pack"
            | "package"
            | "publish"
            | "run"
            | "start"
            | "sync"
            | "test"
            | "vet"
    )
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
            ("cargo test | awk '{print $1}' # {x", "cargo test + awk"),
            ("(cd x && make -j4 all)", "make all"),
            ("xcodebuild -scheme App test", "xcodebuild test"),
            ("python3 -m pytest tests", "pytest"),
            ("python3.14 tools/a.py", "tools/a.py"),
            ("for i in 1 2; do scripts/bot $i; done", "scripts/bot"),
            ("if test -d x; then bash -eu scripts/a; fi", "scripts/a"),
            ("echo hi; true", ""),
            ("$TOOL run", ""),
            ("unfinished 'quote", ""),
        ] {
            assert_eq!(super::kind(text), kind, "{text}");
        }
    }
    #[test]
    fn kinds_keep_no_secrets() {
        for text in [
            "npm --token Secret publish",
            "npm run Secret",
            "make deploy Secret",
            "docker login -p Secret",
            "python3 -W Secret scripts/a",
            "python3 -c Secret",
            "./python-report Secret",
            "node -e Secret",
            "bash -o Secret scripts/a",
            "sh -s Secret",
            "perl -e Secret",
            "cat > key <<EOF\nSecret\nEOF\nscripts/a",
            "python3 - <<'EOF'\nSecret\nEOF",
            "cargo test # old; Secret",
            "cargo test # don't; Secret\nmake # isn't; Secret",
            "KEY=${KEY:-Secret} scripts/a",
            "scripts/a ${KEY-Secret}",
            "scripts/a x{Secret,b}",
            "keys=(Secret b); scripts/a",
            "scripts/a \"$(echo \"x; Secret\")\"",
            "scripts/a `echo; Secret`",
            "scripts/a $'it\\'s; Secret' 'x'",
            "case $x in a) scripts/a;; Secret) scripts/b;; esac",
            "[[ $x == a || Secret ]] && scripts/a",
            "((x = 1 || Secret))",
            "for i in Secret; do scripts/a; done",
            "sh -c 'npm --token Secret publish; cat <<EOF\nSecret\nEOF'",
            "KEY=Secret scripts/a --key Secret --key=Secret",
            "scripts/a \\\nSecret",
        ] {
            let kind = super::kind(text);
            assert!(!kind.contains("Secret"), "{text}: {kind}");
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
