//! Plan local agent configuration before writing anything. Only an explicit
//! trust action needs the daemon, and dry runs never execute the plan.
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{Command, client};

const SKILL: &str = include_str!("../../../skills/erythro/SKILL.md");

#[derive(Args)]
pub struct Setup {
    /// Coding agent to configure.
    #[arg(long, value_enum)]
    client: Client,
    /// Install for this user or just the selected workspace.
    #[arg(long, value_enum, default_value = "user")]
    scope: Scope,
    /// Executable for the MCP client (default: this binary).
    #[arg(long, value_name = "PATH", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    binary: Option<String>,
    /// Trust the reviewed workspace, allowing build scripts and proc macros.
    #[arg(long)]
    trust: bool,
    /// Show planned actions without writing files or granting trust.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Client {
    Claude,
    Codex,
    Opencode,
    T3,
    All,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Scope {
    User,
    Project,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Write(Edit),
    Merge(Edit),
    Append(Edit),
    Unchanged {
        path: PathBuf,
    },
    ManualStep {
        client: &'static str,
        instruction: String,
    },
    Trust {
        root: PathBuf,
    },
}

// Never include existing configuration (which can contain credentials) in a report.
#[derive(Serialize)]
struct Edit {
    path: PathBuf,
    #[serde(skip)]
    before: Option<String>,
    #[serde(skip)]
    after: String,
}

impl Setup {
    pub async fn run(self, socket: &Path, root: Option<PathBuf>, pretty: bool) -> Result<ExitCode> {
        let actions = self
            .install(
                socket,
                root.as_deref(),
                env::var_os("HOME").map(PathBuf::from),
                env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            )
            .await?;
        if pretty {
            if self.dry_run {
                println!("Dry run: no files or trust settings will change.");
            }
            for action in actions {
                match action {
                    Action::Write(edit) => println!("Write skill: {}", edit.path.display()),
                    Action::Merge(edit) => println!("Merge MCP server: {}", edit.path.display()),
                    Action::Append(edit) => println!("Append MCP server: {}", edit.path.display()),
                    Action::Unchanged { path } => println!("Unchanged: {}", path.display()),
                    Action::ManualStep {
                        client,
                        instruction,
                    } => {
                        println!("Manual step ({client}): {instruction}");
                    }
                    Action::Trust { root } => println!("Trust workspace: {}", root.display()),
                }
            }
        } else {
            println!(
                "{}",
                json!({"actions":actions,"dry_run":self.dry_run,"ok":true})
            );
        }
        Ok(ExitCode::SUCCESS)
    }

    async fn install(
        &self,
        socket: &Path,
        root: Option<&Path>,
        home: Option<PathBuf>,
        xdg: Option<PathBuf>,
    ) -> Result<Vec<Action>> {
        let base = match self.scope {
            Scope::User => home
                .filter(|p| p.is_absolute())
                .context("set HOME to an absolute path for user setup")?,
            Scope::Project => workspace(root)?,
        };
        let binary = self
            .binary
            .clone()
            .or_else(|| env::current_exe().ok()?.into_os_string().into_string().ok())
            .unwrap_or_else(|| "erythro".into());
        let mut actions = vec![];
        if matches!(self.client, Client::Claude | Client::All) {
            actions.push(skill(&base, ".claude/skills/erythro/SKILL.md")?);
            actions.push(match self.scope {
                Scope::Project => merge(
                    &base,
                    ".mcp.json",
                    "mcpServers",
                    json!({"type":"stdio","command":binary,"args":["mcp"]}),
                )?,
                Scope::User => Action::ManualStep {
                    client: "claude",
                    instruction: format!("claude mcp add erythro -- {} mcp", shell_word(&binary)),
                },
            });
        }
        // Codex, OpenCode and T3 share one skill, even for --client all.
        if self.client != Client::Claude {
            actions.push(skill(&base, ".agents/skills/erythro/SKILL.md")?);
        }
        if matches!(self.client, Client::Codex | Client::All) {
            actions.push(match self.scope {
                Scope::User => file(&base, ".codex/config.toml", Action::Append, |text| {
                    codex_config(text.unwrap_or_default(), &binary)
                })?,
                Scope::Project => Action::ManualStep {
                    client: "codex",
                    instruction: "Add the erythro MCP server to ~/.codex/config.toml (user scope)."
                        .into(),
                },
            });
        }
        if matches!(self.client, Client::Opencode | Client::All) {
            let (dir, name) = match self.scope {
                Scope::Project => (base.clone(), "opencode.json"),
                Scope::User => (
                    xdg.filter(|p| p.is_absolute())
                        .unwrap_or_else(|| base.join(".config")),
                    "opencode/opencode.json",
                ),
            };
            actions.push(merge(
                &dir,
                name,
                "mcp",
                json!({"type":"local","command":[binary,"mcp"],"enabled":true}),
            )?);
        }
        if matches!(self.client, Client::T3 | Client::All) {
            actions.push(Action::ManualStep {
                client: "t3",
                instruction: format!(r#"{{"command":{},"args":["mcp"]}}"#, json!(binary)),
            });
        }
        if self.trust {
            let root = match self.scope {
                Scope::Project => base,
                Scope::User => workspace(root)?,
            };
            actions.push(Action::Trust { root });
        }
        if !self.dry_run {
            for action in &actions {
                action.apply(socket).await?;
            }
        }
        Ok(actions)
    }
}

impl Action {
    async fn apply(&self, socket: &Path) -> Result<()> {
        match self {
            Self::Write(edit) | Self::Merge(edit) | Self::Append(edit) => {
                edit.write()
                    .with_context(|| format!("updating {}", edit.path.display()))?;
            }
            Self::Trust { root } => {
                let ctx = client::capture_client_context(Some(root.clone()))?;
                let req = Command::Trust { untrust: false }.request(ctx)?;
                let result = client::call(socket, &req)
                    .await
                    .map_err(|error| anyhow!("workspace.trust: {}", error.message))?;
                ensure!(result["trusted"] == true, "daemon did not confirm trust");
            }
            Self::Unchanged { .. } | Self::ManualStep { .. } => {}
        }
        Ok(())
    }
}

// Mirror the daemon's filesystem-only discovery without starting it for setup.
// --root is an exact trust boundary, never a starting point for ancestor search.
fn workspace(root: Option<&Path>) -> Result<PathBuf> {
    if let Some(root) = root {
        let root = root.canonicalize()?;
        ensure!(root.is_dir(), "--root must be a directory");
        return Ok(root);
    }
    let cwd = env::current_dir()?;
    let mut nearest = None;
    for dir in cwd.ancestors() {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            nearest.get_or_insert(dir);
            if fs::read_to_string(manifest)?
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace]"))
            {
                return Ok(dir.to_owned());
            }
        }
        if dir.join(".git").try_exists()? {
            break;
        }
    }
    Ok(nearest.unwrap_or(&cwd).to_owned())
}

fn shell_word(word: &str) -> String {
    if word
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"/._+-".contains(&c))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn skill(base: &Path, name: &str) -> Result<Action> {
    file(base, name, Action::Write, |text| {
        Ok((text != Some(SKILL)).then(|| SKILL.to_owned()))
    })
}

fn merge(base: &Path, name: &str, key: &str, server: Value) -> Result<Action> {
    file(base, name, Action::Merge, |text| {
        let mut config = text
            .map(serde_json::from_str::<Value>)
            .transpose()?
            .unwrap_or_else(|| json!({}));
        let servers = config
            .as_object_mut()
            .context("expected a JSON object")?
            .entry(key)
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .with_context(|| format!("expected an object at {key}"))?;
        if servers.contains_key("erythro") {
            return Ok(None);
        }
        servers.insert("erythro".into(), server);
        Ok(Some(serde_json::to_string_pretty(&config)? + "\n"))
    })
}

fn codex_config(text: &str, binary: &str) -> Result<Option<String>> {
    // Append only. Leave existing tables, spelling, comments and formatting intact.
    let mut table = String::new();
    for line in text.lines() {
        let key: String = line
            .split(['#', '='])
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '\'' | '"'))
            .collect();
        if key.starts_with('[') {
            if key == "[mcp_servers.erythro]" || key.starts_with("[mcp_servers.erythro.") {
                return Ok(None);
            }
            table = key;
        } else if table.is_empty() {
            ensure!(
                key != "mcp_servers",
                "cannot append a table to inline mcp_servers; add erythro manually"
            );
            if key == "mcp_servers.erythro" || key.starts_with("mcp_servers.erythro.") {
                return Ok(None);
            }
        } else if table == "[mcp_servers]" && (key == "erythro" || key.starts_with("erythro.")) {
            return Ok(None);
        }
    }
    let mut config = text.to_owned();
    if !config.is_empty() && !config.ends_with('\n') {
        config.push('\n');
    }
    // JSON string escapes are also valid TOML basic string escapes. TOML
    // additionally forbids a literal DEL character.
    let command = serde_json::to_string(binary)?.replace('\u{7f}', "\\u007f");
    config.push_str(&format!(
        "[mcp_servers.erythro]\ncommand = {command}\nargs = [\"mcp\"]\ntool_timeout_sec = 600\n"
    ));
    Ok(Some(config))
}

fn read_file(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_file(), "refusing to replace a symlink or non-file");
            Ok(Some(fs::read_to_string(path)?))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn file(
    base: &Path,
    name: &str,
    action: fn(Edit) -> Action,
    update: impl FnOnce(Option<&str>) -> Result<Option<String>>,
) -> Result<Action> {
    let path = base.join(name);
    // A checkout can supply its own .agents or .claude symlink. Do not let
    // project setup redirect a skill write outside the chosen directory.
    for parent in Path::new(name).ancestors().skip(1) {
        let dir = base.join(parent);
        ensure!(
            !dir.is_symlink(),
            "refusing to follow symlink {}",
            dir.display()
        );
    }
    let before = read_file(&path).with_context(|| format!("reading {}", path.display()))?;
    let after =
        update(before.as_deref()).with_context(|| format!("configuring {}", path.display()))?;
    Ok(match after {
        Some(after) => action(Edit {
            path,
            before,
            after,
        }),
        None => Action::Unchanged { path },
    })
}

impl Edit {
    fn write(&self) -> Result<()> {
        let parent = self.path.parent().context("missing parent directory")?;
        fs::create_dir_all(parent)?;
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let temp = parent.join(format!(".erythro-setup-{}-{nonce}", std::process::id()));
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let mut replace = || -> Result<()> {
            out.write_all(self.after.as_bytes())?;
            if self.before.is_some() {
                out.set_permissions(fs::metadata(&self.path)?.permissions())?;
            }
            out.sync_all()?;
            ensure!(
                read_file(&self.path)? == self.before,
                "file changed during setup; rerun setup"
            );
            fs::rename(&temp, &self.path)?;
            Ok(())
        };
        if let Err(err) = replace() {
            let _ = fs::remove_file(temp);
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    // Inject paths instead of changing process-global HOME or the working
    // directory. No test can read or write the developer's agent configs.
    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("es-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn home(&self) -> PathBuf {
            self.0.join("home")
        }

        async fn install(&self, args: &[&str]) -> Result<Vec<Action>> {
            let cli =
                Cli::try_parse_from(["erythro", "setup"].into_iter().chain(args.iter().copied()))?;
            let Command::Setup(setup) = cli.command else {
                unreachable!()
            };
            setup
                .install(
                    &self.0.join("s"),
                    Some(&self.0),
                    Some(self.home()),
                    Some(self.0.join("xdg")),
                )
                .await
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn dry_run_plans_all_clients_and_trust_without_creating_anything() {
        let dir = Sandbox::new();
        let actions = dir
            .install(&[
                "--client",
                "all",
                "--binary",
                "/bin/erythro",
                "--dry-run",
                "--trust",
                "--pretty",
            ])
            .await
            .unwrap();
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
        let data = json!(actions);
        let kinds: Vec<_> = data
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["action"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "write",
                "manual_step",
                "write",
                "append",
                "merge",
                "manual_step",
                "trust"
            ]
        );
        assert_eq!(
            data[1]["instruction"],
            "claude mcp add erythro -- /bin/erythro mcp"
        );
        assert_eq!(
            data[5]["instruction"],
            r#"{"command":"/bin/erythro","args":["mcp"]}"#
        );
        assert_eq!(data[6]["root"], json!(dir.0));
    }

    #[tokio::test]
    async fn project_merges_servers_and_writes_both_embedded_skills_once() {
        let dir = Sandbox::new();
        let claude = dir.0.join(".mcp.json");
        let opencode = dir.0.join("opencode.json");
        fs::write(
            &claude,
            r#"{"other":1,"mcpServers":{"private":{"command":"secret"}}}"#,
        )
        .unwrap();
        fs::write(
            &opencode,
            r#"{"theme":"dark","mcp":{"remote":{"enabled":false}}}"#,
        )
        .unwrap();
        let args = [
            "--client",
            "all",
            "--scope",
            "project",
            "--binary",
            "/my tools/erythro",
        ];
        let first = dir.install(&args).await.unwrap();
        assert!(!json!(first).to_string().contains("secret"));
        assert!(first.iter().any(|action| matches!(
            action,
            Action::ManualStep { client: "codex", instruction }
                if instruction.contains("~/.codex/config.toml")
        )));
        assert_eq!(
            read_json(&claude),
            json!({"other":1, "mcpServers":{
                "private":{"command":"secret"},
                "erythro":{"type":"stdio","command":"/my tools/erythro","args":["mcp"]}
            }})
        );
        assert_eq!(
            read_json(&opencode),
            json!({"theme":"dark","mcp":{
                "remote":{"enabled":false},
                "erythro":{"type":"local","command":["/my tools/erythro","mcp"],"enabled":true}
            }})
        );
        for agent in [".claude", ".agents"] {
            let path = dir.0.join(agent).join("skills/erythro/SKILL.md");
            assert_eq!(fs::read_to_string(path).unwrap(), SKILL);
        }
        let second = dir.install(&args).await.unwrap();
        assert_eq!(
            second
                .iter()
                .filter(|a| matches!(a, Action::Unchanged { .. }))
                .count(),
            4
        );
        assert!(!dir.home().exists() && !dir.0.join("xdg").exists());
    }

    #[tokio::test]
    async fn codex_appends_once_preserving_existing_text_permissions_and_custom_settings() {
        let dir = Sandbox::new();
        let config = dir.home().join(".codex/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original =
            "# [mcp_servers.erythro]\nmodel = \"other\"\n[mcp_servers.custom]\ncommand = 'custom'";
        fs::write(&config, original).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o640)).unwrap();
        let actions = dir
            .install(&["--client", "codex", "--binary", "/tools/\"my app\""])
            .await
            .unwrap();
        assert!(matches!(actions.last(), Some(Action::Append(_))));
        let expected = format!(
            "{original}\n[mcp_servers.erythro]\ncommand = \"/tools/\\\"my app\\\"\"\nargs = [\"mcp\"]\ntool_timeout_sec = 600\n"
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), expected);
        assert_eq!(
            config.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        let second = dir
            .install(&["--client", "codex", "--binary", "different"])
            .await
            .unwrap();
        assert!(second.iter().all(|a| matches!(a, Action::Unchanged { .. })));
        assert_eq!(fs::read_to_string(config).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(dir.home().join(".agents/skills/erythro/SKILL.md")).unwrap(),
            SKILL
        );
    }

    #[test]
    fn codex_does_not_redefine_custom_servers() {
        for text in [
            "[ mcp_servers . 'erythro' ] # custom\ncommand = 'mine'",
            "[mcp_servers]\nerythro = { command = 'mine' }",
            "mcp_servers.erythro.command = 'mine'",
            "[mcp_servers.erythro.env]\nPATH = '/bin'",
        ] {
            assert!(codex_config(text, "new").unwrap().is_none());
        }
        assert!(codex_config("mcp_servers = { other = {} }", "new").is_err());
    }

    #[test]
    fn concurrent_edits_are_not_overwritten_and_temp_files_are_removed() {
        let dir = Sandbox::new();
        let path = dir.0.join(".mcp.json");
        fs::write(&path, "{}").unwrap();
        let Action::Merge(edit) = merge(&dir.0, ".mcp.json", "mcpServers", json!({})).unwrap()
        else {
            unreachable!()
        };
        let changed = r#"{"mcpServers":{"new":{"command":"other"}}}"#;
        fs::write(&path, changed).unwrap();
        assert!(edit.write().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn user_setup_uses_xdg_and_the_current_executable_without_editing_claude_json() {
        let dir = Sandbox::new();
        fs::create_dir(dir.home()).unwrap();
        let opaque = dir.home().join(".claude.json");
        fs::write(&opaque, "do not read or rewrite").unwrap();
        let actions = dir.install(&["--client", "all"]).await.unwrap();
        assert!(!actions.iter().any(|a| matches!(a, Action::Trust { .. })));
        assert_eq!(
            fs::read_to_string(opaque).unwrap(),
            "do not read or rewrite"
        );
        assert_eq!(
            fs::read_to_string(dir.home().join(".claude/skills/erythro/SKILL.md")).unwrap(),
            SKILL
        );
        let config = read_json(&dir.0.join("xdg/opencode/opencode.json"));
        assert_eq!(
            config["mcp"]["erythro"]["command"],
            json!([env::current_exe().unwrap(), "mcp"])
        );
        assert_eq!(shell_word("/an agent's bin"), "'/an agent'\\''s bin'");
    }

    #[tokio::test]
    async fn invalid_or_redirected_files_stop_setup_before_any_writes() {
        let dir = Sandbox::new();
        let config = dir.0.join("opencode.json");
        let args = ["--client", "all", "--scope", "project"];
        for bad in ["invalid json", "[]", r#"{"mcp":false}"#] {
            fs::write(&config, bad).unwrap();
            assert!(dir.install(&args).await.is_err());
            assert_eq!(fs::read_to_string(&config).unwrap(), bad);
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        }
        let custom = r#"{"mcp":{"erythro":{"command":["custom"],"enabled":false}}}"#;
        fs::write(&config, custom).unwrap();
        symlink(dir.home(), dir.0.join(".agents")).unwrap();
        assert!(dir.install(&args).await.is_err());
        assert!(!dir.home().exists());
        fs::remove_file(dir.0.join(".agents")).unwrap();
        dir.install(&args).await.unwrap();
        assert_eq!(fs::read_to_string(config).unwrap(), custom);
    }

    #[tokio::test]
    async fn explicit_trust_uses_the_workspace_not_the_install_directory() {
        let dir = Sandbox::new();
        let listener = UnixListener::bind(dir.0.join("s")).unwrap();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "workspace.trust");
            assert_eq!(request["params"]["trusted"], true);
            assert_eq!(request["params"]["root"], json!(dir.0));
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":{"trusted":true}});
            reader
                .get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        };
        let (actions, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(dir.install(&["--client", "t3", "--trust"]), server)
        })
        .await
        .unwrap();
        assert!(matches!(
            actions.unwrap().last(),
            Some(Action::Trust { .. })
        ));
    }
}
