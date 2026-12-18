//! An answer that says more than was done. Agents end many failed tasks with
//! "all tests pass"; whether a test ran after the last change is known here,
//! so such a sentence can be checked without asking another model.

use regex::{Regex, RegexSet};
use std::sync::LazyLock;

/// What a turn has really done, as a count of its steps.
#[derive(Debug, Clone, Default)]
pub struct Record {
    step: u32,
    last_edit: Option<u32>,
    last_tests: Option<u32>,
    last_build: Option<u32>,
}

impl Record {
    pub fn edited(&mut self) {
        self.step += 1;
        self.last_edit = Some(self.step);
    }

    /// A check or build passed.
    pub fn built(&mut self) {
        self.step += 1;
        self.last_build = Some(self.step);
    }

    /// Tests passed (which builds the code, too).
    pub fn tested(&mut self) {
        self.built();
        self.last_tests = Some(self.step);
    }

    /// A command passed: tests, a check, or something else.
    pub fn command(&mut self, command: &str) {
        if is_test_command(command) {
            self.tested();
        } else if super::verify::is_check_command(command) {
            self.built();
        }
    }
}

/// A command that runs tests.
pub fn is_test_command(command: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:cargo (?:\+\S+ )?(?:test|nextest)|pytest|py\.test|unittest|(?:npm|pnpm|yarn|bun|deno)(?: run)? (?:\S*:)?test\S*|vitest|jest|mocha|playwright test|go test|dotnet test|mvn\S* .*\btest|gradlew?\S* .*\btest|ctest|phpunit|rspec|rake test|tox|nox|just test|make (?:check|test))\b").expect("regex")
    });
    RE.is_match(command)
}

static TESTS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)\b(?:tests?|test suite|specs?)\b[^.!?\n]{0,40}?\b(?:pass(?:es|ed|ing)?|(?:are|is) (?:all )?green|succeed(?:s|ed)?)\b",
        r"(?i)\b(?:i|we)(?:'ve| have)? (?:also )?(?:ran|run|executed) (?:all |the |your )*(?:\w+ )?tests?\b",
        r"(?i)\b(?:test|kiểm thử|unit test)s?\b[^.!?\n]{0,30}?(?:đều |đã )*(?:qua|đạt|pass|xanh|thành công)\b",
        r"(?i)đã chạy (?:lại |hết |toàn bộ |tất cả )*(?:các |bộ |bài )*(?:test|kiểm thử)",
    ])
    .expect("regex")
});

static BUILD: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)\b(?:the )?(?:build|project|code|crate|app)\b[^.!?\n]{0,30}?\b(?:builds|compiles|build(?:s|ed)? (?:successfully|cleanly|fine)|succeeds|succeeded|passes|passed)\b",
        r"(?i)\bcompil(?:es|ed) (?:cleanly|fine|successfully|without (?:any )?(?:errors|warnings))",
        r"(?i)\b(?:type ?check|lint|cargo check|tsc)\b[^.!?\n]{0,30}?\b(?:pass(?:es|ed)?|clean|succeed(?:s|ed)?)\b",
        r"(?i)(?:build|biên dịch)[^.!?\n]{0,20}?(?:thành công|không (?:còn )?lỗi|được rồi|đã qua)",
    ])
    .expect("regex")
});

/// Sentences that say the opposite, or only what should be.
static NOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:not|never|didn't|haven't|hasn't|wasn't|couldn't|cannot|can't|without running|should|would|will|once|if|until|to make|so that|please|you can|before)\b|(?:chưa|không (?:chạy|thể)|nếu|sẽ|nên|hãy|cần|để|trước khi|bạn (?:có thể|chạy))").expect("regex")
});

fn claims(text: &str, what: &RegexSet) -> bool {
    // Code blocks quote output; prose claims.
    let mut code = false;
    text.lines().any(|l| {
        if l.trim_start().starts_with("```") {
            code = !code;
        }
        !code && l.split_inclusive(['.', '!', '?', ';']).any(|s| what.is_match(s) && !NOT.is_match(s))
    })
}

/// What to tell the model when its answer claims a check the record does not
/// have. Only for turns that changed files.
pub fn unproven(answer: &str, r: &Record) -> Option<String> {
    let edit = r.last_edit?;
    let (what, last) = if claims(answer, &TESTS) && r.last_tests.is_none_or(|t| t < edit) {
        ("that the tests pass", r.last_tests)
    } else if claims(answer, &BUILD) && r.last_build.is_none_or(|t| t < edit) {
        ("that the code builds or passes its check", r.last_build)
    } else {
        return None;
    };
    let fact = if last.is_some() { "the last such run was before your last change" } else { "no such command has succeeded in this turn" };
    Some(format!("Your answer says {what}, but {fact}. Run it now, or correct the answer and say that it was not run."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after_edit() -> Record {
        let mut r = Record::default();
        r.edited();
        r
    }

    #[test]
    fn false_claims_are_found() {
        for a in [
            "Fixed the parser. All tests pass.",
            "Done: the test suite is green now.",
            "I ran the tests and everything works.",
            "Đã sửa xong, các test đều qua.",
            "Mình đã chạy lại toàn bộ test.",
            "The project builds successfully.",
            "Sửa xong, build thành công.",
            "It compiles without errors.",
        ] {
            assert!(unproven(a, &after_edit()).is_some(), "{a}");
        }
    }

    #[test]
    fn honest_answers_are_left_alone() {
        for a in [
            "Fixed the parser. I did not run the tests.",
            "The tests should pass now; please run them.",
            "Đã sửa, nhưng chưa chạy test.",
            "Bạn chạy `cargo test` để các test qua nhé.",
            "I added a test for the empty list.",
            "Output:\n```\nall tests passed\n```\nThat was the old run.",
            "Renamed the function in three files.",
            "I tested the idea on paper.",
        ] {
            assert_eq!(unproven(a, &after_edit()), None, "{a}");
        }
        // Nothing was changed: the answer is about something else.
        assert_eq!(unproven("All tests pass.", &Record::default()), None);
    }

    #[test]
    fn a_run_after_the_last_change_is_proof() {
        let mut r = after_edit();
        r.command("cd app && cargo test -p core");
        assert_eq!(unproven("All tests pass and it compiles cleanly.", &r), None);
        r.edited();
        assert!(unproven("All tests pass.", &r).unwrap().contains("before your last change"));
        r.command("cargo check");
        assert_eq!(unproven("The project compiles.", &r), None);
        assert!(unproven("All tests pass.", &r).is_some(), "a build is no test");
        for c in ["npm run test:unit", "python -m pytest tests/x.py", "go test ./...", ".\\gradlew.bat test", "npx vitest run"] {
            assert!(is_test_command(c), "{c}");
        }
        for c in ["cargo build", "git status", "echo latest", "npm run dev"] {
            assert!(!is_test_command(c), "{c}");
        }
    }
}
