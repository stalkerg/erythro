//! Strict subset of TOML for the workspace's L3 test defaults.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::str::{Chars, Lines};

use erythro_protocol::BackendError;

use crate::{MAX_SMALL_CONFIG_BYTES, blocking};

#[derive(Debug, Default)]
pub(crate) struct TestConfig {
    pub env: BTreeMap<String, String>,
    pub test_threads: Option<usize>,
    pub nextest_profile: Option<String>,
    pub extra_args: Vec<String>,
    pub setup: Vec<String>,
    pub teardown: Vec<String>,
}

fn error(message: impl std::fmt::Display) -> BackendError {
    BackendError::Execution(format!(".erythro.toml: {message}"))
}

/// Called only by L3 after the daemon has admitted a trusted workspace.
pub(crate) async fn load(root: &Path) -> Result<TestConfig, BackendError> {
    let root = root.to_owned();
    let text = blocking(move || {
        if root.canonicalize()? != root {
            return Err(io::Error::other("workspace root changed"));
        }
        // Do not follow a link into another workspace or block on a FIFO.
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(".erythro.toml"))
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            file => file?,
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular file"));
        }
        let mut text = String::new();
        file.take(MAX_SMALL_CONFIG_BYTES + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > MAX_SMALL_CONFIG_BYTES {
            return Err(io::Error::other("configuration exceeds 64 KiB"));
        }
        Ok(text)
    })
    .await
    .map_err(error)?;
    parse(&text)
}

fn parse(input: &str) -> Result<TestConfig, BackendError> {
    let mut parser = Parser {
        lines: input.lines(),
        line: 0,
        rest: "",
    };
    parser
        .document()
        .map_err(|e| error(format!("line {}: {e}", parser.line)))
}

type Parsed<T> = Result<T, String>;

/// Only arrays may continue onto another line. Consume comments between
/// tokens, never by splitting a line that may contain a quoted '#'.
struct Parser<'a> {
    lines: Lines<'a>,
    line: usize,
    rest: &'a str,
}

impl Parser<'_> {
    fn document(&mut self) -> Parsed<TestConfig> {
        let mut test = TestConfig::default();
        let mut seen = BTreeSet::new();
        let mut table = "";
        while self.next_line()? {
            if self.eat('[') {
                if self.key()? != "test" {
                    return Err("unknown table; expected [test] or [test.env]".into());
                }
                table = if self.eat('.') {
                    if self.key()? != "env" {
                        return Err("unknown table; expected [test.env]".into());
                    }
                    "env"
                } else {
                    "test"
                };
                self.expect(']')?;
                // An inline env table cannot be extended with [test.env].
                let key = if table == "env" { "env" } else { "[test]" };
                if !seen.insert(key.to_owned()) {
                    return Err(format!("duplicate {key} table"));
                }
            } else if table == "env" {
                self.env_entry(&mut test.env)?;
            } else if table == "test" {
                let key = self.key()?;
                self.expect('=')?;
                if !seen.insert(key.clone()) {
                    return Err(format!("duplicate test.{key}"));
                }
                match key.as_str() {
                    "test_threads" => test.test_threads = Some(self.positive_integer()?),
                    "nextest_profile" => {
                        let profile = self.string()?;
                        if profile.is_empty() {
                            return Err("nextest_profile must not be empty".into());
                        }
                        test.nextest_profile = Some(profile);
                    }
                    "extra_args" => test.extra_args = self.array()?,
                    "setup" => test.setup = self.command()?,
                    "teardown" => test.teardown = self.command()?,
                    "env" => self.inline_env(&mut test.env)?,
                    _ => return Err(format!("unknown key test.{key}")),
                }
            } else {
                return Err("expected [test] or [test.env]".into());
            }
            if !self.at_end() {
                return Err("unexpected trailing input".into());
            }
        }
        Ok(test)
    }

    fn next_line(&mut self) -> Parsed<bool> {
        for line in self.lines.by_ref() {
            self.line += 1;
            if line.bytes().any(|b| (b < b' ' && b != b'\t') || b == 0x7f) {
                return Err("invalid control character".into());
            }
            self.rest = line.trim_start_matches([' ', '\t']);
            if !self.rest.is_empty() && !self.rest.starts_with('#') {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn at_end(&self) -> bool {
        self.rest.is_empty() || self.rest.starts_with('#')
    }

    fn eat(&mut self, token: char) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest.trim_start_matches([' ', '\t']);
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: char) -> Parsed<()> {
        if !self.eat(token) {
            return Err(format!("expected '{token}'"));
        }
        Ok(())
    }

    fn key(&mut self) -> Parsed<String> {
        if self.rest.starts_with(['"', '\'']) {
            return self.string();
        }
        let len = self
            .rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            .count();
        if len == 0 {
            return Err("expected a key".into());
        }
        let (key, rest) = self.rest.split_at(len);
        self.rest = rest.trim_start_matches([' ', '\t']);
        Ok(key.into())
    }

    fn string(&mut self) -> Parsed<String> {
        let mut chars = self.rest.chars();
        let Some(quote @ ('"' | '\'')) = chars.next() else {
            return Err("expected a quoted string".into());
        };
        let mut value = String::new();
        while let Some(ch) = chars.next() {
            if ch == quote {
                self.rest = chars.as_str().trim_start_matches([' ', '\t']);
                return Ok(value);
            }
            if quote == '"' && ch == '\\' {
                value.push(escape(&mut chars)?);
            } else {
                value.push(ch);
            }
        }
        Err("unterminated string".into())
    }

    fn positive_integer(&mut self) -> Parsed<usize> {
        let invalid = || "test_threads must be a positive integer".to_owned();
        let end = self.rest.find([' ', '\t', '#']).unwrap_or(self.rest.len());
        let (raw, rest) = self.rest.split_at(end);
        self.rest = rest.trim_start_matches([' ', '\t']);
        let digits = raw.strip_prefix('+').unwrap_or(raw);
        if digits.starts_with('0')
            || digits
                .split('_')
                .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(invalid());
        }
        digits.replace('_', "").parse().map_err(|_| invalid())
    }

    fn command(&mut self) -> Parsed<Vec<String>> {
        let argv = self.array()?;
        if argv.first().is_some_and(String::is_empty) {
            return Err("hook executable must not be empty".into());
        }
        Ok(argv)
    }

    fn array(&mut self) -> Parsed<Vec<String>> {
        self.expect('[')?;
        let mut values = Vec::new();
        let mut need_comma = false;
        loop {
            if self.at_end() && !self.next_line()? {
                return Err("unterminated array".into());
            }
            if self.eat(']') {
                return Ok(values);
            }
            if need_comma {
                self.expect(',')?;
            } else {
                values.push(self.string()?);
            }
            need_comma = !need_comma;
        }
    }

    fn env_entry(&mut self, env: &mut BTreeMap<String, String>) -> Parsed<()> {
        let key = self.key()?;
        if key.is_empty() || key.contains('=') {
            return Err("invalid environment variable name".into());
        }
        self.expect('=')?;
        if env.insert(key.clone(), self.string()?).is_some() {
            return Err(format!("duplicate test.env.{key}"));
        }
        Ok(())
    }

    fn inline_env(&mut self, env: &mut BTreeMap<String, String>) -> Parsed<()> {
        self.expect('{')?;
        if self.eat('}') {
            return Ok(());
        }
        loop {
            self.env_entry(env)?;
            if self.eat('}') {
                return Ok(());
            }
            self.expect(',')?;
        }
    }
}

fn escape(chars: &mut Chars<'_>) -> Parsed<char> {
    Ok(match chars.next() {
        Some('b') => '\u{8}',
        Some('t') => '\t',
        Some('n') => '\n',
        Some('f') => '\u{c}',
        Some('r') => '\r',
        Some(c @ ('"' | '\\')) => c,
        Some(c @ ('u' | 'U')) => {
            let mut value = 0;
            for _ in 0..if c == 'u' { 4 } else { 8 } {
                let Some(digit) = chars.next().and_then(|d| d.to_digit(16)) else {
                    return Err("invalid Unicode escape".into());
                };
                value = value * 16 + digit;
            }
            // All values are eventually passed to exec as argv or env.
            char::from_u32(value)
                .filter(|c| *c != '\0')
                .ok_or("invalid Unicode scalar or NUL")?
        }
        _ => return Err("invalid string escape".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_quoted_values_and_multiline_arrays() {
        let test = parse(
            r#"
            # Project defaults
            [test] # not a string
            test_threads = 1
            nextest_profile = 'ci'
            extra_args = [
                "--nocapture", # a comment
                '--skip',
                "tag#1,]\"\\\t\n\u03bb\U0001F980",
            ]
            setup = ["scripts/setup", 'a\b # value']
            teardown = ["cleanup"]

            [test.env]
            RUST_LOG = "warn" # another comment
            "URL" = 'db://host/?a=1#frag'
        "#,
        )
        .unwrap();
        assert_eq!(test.test_threads, Some(1));
        assert_eq!(test.nextest_profile.as_deref(), Some("ci"));
        assert_eq!(
            test.extra_args,
            ["--nocapture", "--skip", "tag#1,]\"\\\t\nλ🦀"]
        );
        assert_eq!(test.setup, ["scripts/setup", r"a\b # value"]);
        assert_eq!(test.teardown, ["cleanup"]);
        assert_eq!(test.env["RUST_LOG"], "warn");
        assert_eq!(test.env["URL"], "db://host/?a=1#frag");
    }

    #[test]
    fn inline_env_and_optional_tables() {
        let test = parse("[test]\r\nenv = { A = \"#=,}\", 'B' = 'x' } # ok\r\n").unwrap();
        assert_eq!(test.env["A"], "#=,}");
        assert_eq!(test.env["B"], "x");
        assert!(test.setup.is_empty() && test.test_threads.is_none());
        assert!(parse("# empty").unwrap().env.is_empty());
        assert!(parse("[test]\nenv = {}").unwrap().env.is_empty());
        assert_eq!(parse("[test.env]\nA=''").unwrap().env["A"], "");
    }

    #[test]
    fn rejects_unknown_syntax_types_and_redefinitions_with_a_line_number() {
        for case in [
            "[tset]",
            "[test.foo]",
            "[test",
            "test_threads = 1",
            "[test]\ntest_thread = 1",
            "[test]\ntest_threads = 0",
            "[test]\ntest_threads = -1",
            "[test]\ntest_threads = 01",
            "[test]\ntest_threads = 1.5",
            "[test]\ntest_threads = '2'",
            "[test]\nnextest_profile = ''",
            "[test]\nsetup = 'sh'",
            "[test]\nsetup = ['']",
            "[test]\nsetup = ['sh'\n'-e']",
            "[test]\nsetup = [1]",
            "[test]\nsetup = [,]",
            "[test]\nsetup = ['sh', # unterminated",
            "[test]\nextra_args = [] junk",
            "[test]\nextra_args = []\nextra_args = []",
            "[test]\n[test]",
            "[test.env]\n[test.env]",
            "[test]\nenv={}\n[test.env]",
            "[test.env]\n[test]\nenv={}",
            "[test]\nenv={A='x', A='y'}",
            "[test.env]\nA='x'\nA='x'",
            "[test.env]\nA = true",
            "[test]\nenv={A='x' B='y'}",
            "[test]\nenv={A='x',}",
            "[test.env]\n'A=B'='x'",
            "[test.env]\nA = 'oops",
            "[test.env]\nA=\"\\q\"",
            "[test.env]\nA=\"\\u0000\"",
            "[test.env]\nA=\"\\uD800\"",
            "[test.env]\nA=\"\\UFFFFFFFF\"",
        ] {
            let Err(BackendError::Execution(msg)) = parse(case) else {
                panic!("expected a configuration error for {case:?}");
            };
            assert!(msg.starts_with(".erythro.toml: line "), "{case:?}: {msg}");
        }
        let error = parse("[test]\n# comment\ntest_thread = 2").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("line 3: unknown key test.test_thread")
        );
    }
}
