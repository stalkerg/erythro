//! Strict `.erythro.toml` parsing for the workspace's L3 test defaults.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::backends::BackendError;
use toml_edit::{ImDocument, Item, TableLike};

use crate::launch::cargo::{MAX_SMALL_CONFIG_BYTES, blocking};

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

fn line_at(input: &str, offset: usize) -> usize {
    let clamped = offset.min(input.len());
    1 + input.as_bytes()[..clamped]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

fn line_error(
    input: &str,
    span: Option<Range<usize>>,
    msg: impl std::fmt::Display,
) -> BackendError {
    let line = span.map_or(1, |r| line_at(input, r.start));
    error(format!("line {line}: {msg}"))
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

fn check_string(input: &str, span: Option<Range<usize>>, s: &str) -> Result<String, BackendError> {
    if s.contains('\0') {
        return Err(line_error(input, span, "invalid NUL character in string"));
    }
    Ok(s.to_owned())
}

fn parse_string_array(
    input: &str,
    item: &Item,
    fallback: Option<Range<usize>>,
) -> Result<Vec<String>, BackendError> {
    let span = item.span().or(fallback);
    let arr = item
        .as_array()
        .ok_or_else(|| line_error(input, span.clone(), "expected an array of strings"))?;
    let mut values = Vec::with_capacity(arr.len());
    for entry in arr.iter() {
        let entry_span = entry.span().or_else(|| span.clone());
        let s = entry
            .as_str()
            .ok_or_else(|| line_error(input, entry_span.clone(), "expected a quoted string"))?;
        values.push(check_string(input, entry_span, s)?);
    }
    Ok(values)
}

fn parse_env(
    input: &str,
    table: &dyn TableLike,
    env: &mut BTreeMap<String, String>,
) -> Result<(), BackendError> {
    for (key, item) in table.iter() {
        let key_span = table
            .key(key)
            .and_then(|k| k.span())
            .or_else(|| item.span());
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(line_error(
                input,
                key_span,
                "invalid environment variable name",
            ));
        }
        let val_span = item.span().or(key_span);
        let value = item
            .as_str()
            .ok_or_else(|| line_error(input, val_span.clone(), "expected a quoted string"))?;
        env.insert(key.to_owned(), check_string(input, val_span, value)?);
    }
    Ok(())
}

fn parse(input: &str) -> Result<TestConfig, BackendError> {
    let doc = ImDocument::parse(input).map_err(|e| line_error(input, e.span(), e.message()))?;
    let mut config = TestConfig::default();

    for (key, item) in doc.as_table().iter() {
        let key_span = doc
            .as_table()
            .key(key)
            .and_then(|k| k.span())
            .or_else(|| item.span());
        if key != "test" {
            return Err(line_error(
                input,
                key_span,
                "unknown table; expected [test] or [test.env]",
            ));
        }
        let test_table = item
            .as_table_like()
            .ok_or_else(|| line_error(input, key_span.clone(), "expected [test] or [test.env]"))?;
        for (field, value) in test_table.iter() {
            let field_span = test_table
                .key(field)
                .and_then(|k| k.span())
                .or_else(|| value.span());
            match field {
                "test_threads" => {
                    let n = value
                        .as_integer()
                        .and_then(|v| usize::try_from(v).ok())
                        .filter(|&v| v > 0)
                        .ok_or_else(|| {
                            line_error(
                                input,
                                value.span().or(field_span),
                                "test_threads must be a positive integer",
                            )
                        })?;
                    config.test_threads = Some(n);
                }
                "nextest_profile" => {
                    let s = value.as_str().ok_or_else(|| {
                        line_error(
                            input,
                            value.span().or(field_span.clone()),
                            "expected a quoted string",
                        )
                    })?;
                    let profile = check_string(input, value.span().or(field_span.clone()), s)?;
                    if profile.is_empty() {
                        return Err(line_error(
                            input,
                            value.span().or(field_span),
                            "nextest_profile must not be empty",
                        ));
                    }
                    config.nextest_profile = Some(profile);
                }
                "extra_args" => {
                    config.extra_args = parse_string_array(input, value, field_span)?;
                }
                "setup" => {
                    let argv = parse_string_array(input, value, field_span.clone())?;
                    if argv.first().is_some_and(String::is_empty) {
                        return Err(line_error(
                            input,
                            value.span().or(field_span),
                            "hook executable must not be empty",
                        ));
                    }
                    config.setup = argv;
                }
                "teardown" => {
                    let argv = parse_string_array(input, value, field_span.clone())?;
                    if argv.first().is_some_and(String::is_empty) {
                        return Err(line_error(
                            input,
                            value.span().or(field_span),
                            "hook executable must not be empty",
                        ));
                    }
                    config.teardown = argv;
                }
                "env" => {
                    let env_table = value.as_table_like().ok_or_else(|| {
                        line_error(
                            input,
                            value.span().or(field_span),
                            "expected a table for test.env",
                        )
                    })?;
                    parse_env(input, env_table, &mut config.env)?;
                }
                _ => {
                    return Err(line_error(
                        input,
                        field_span,
                        format!("unknown key test.{field}"),
                    ));
                }
            }
        }
    }
    Ok(config)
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
