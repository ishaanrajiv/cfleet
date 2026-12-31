// Tokenize separators outside quotes. A shell expansion or an unrecognized
// executable is enough uncertainty to keep a graphics slot reserved.
pub fn compile_only(s: &str) -> bool {
    if ["$(", "`", "<(", ">("].iter().any(|op| s.contains(op)) {
        return false;
    }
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
        return false;
    }
    let mut build = false;
    for segment in text.split('\0') {
        let Some(words) = shlex::split(segment) else {
            return false;
        };
        let mut w = words.as_slice();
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
        let Some(tool) = w.first() else { continue };
        if (tool == "swift" && w.get(1).is_some_and(|x| x == "build"))
            || (tool == "xcodebuild" && !w.iter().any(|a| a.starts_with("test")))
        {
            build = true;
        } else if !matches!(
            tool.as_str(),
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
        ) {
            return false;
        }
    }
    build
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
