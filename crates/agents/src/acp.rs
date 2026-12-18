//! A minimal Agent Client Protocol (ACP) client: JSON-RPC 2.0, one message
//! per line, over an agent subprocess's stdin and stdout.
//!
//! One [`Turn`] starts the agent in the working repository, opens a session,
//! sends one prompt and streams what comes back as [`Event`]s until the turn
//! ends. diffbrew advertises no file-system or terminal capability: the agent
//! edits with its own tools, and every permission it asks for goes to the
//! person ([`Event::Permission`]), never answered on their behalf.
//!
//! The agent starts only from [`Turn::start`], which the app calls when the
//! person presses Send; nothing here runs during passive reads.

use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

/// The longest JSON-RPC line read from an agent.
const MAX_LINE: u64 = 16 * 1024 * 1024;
/// Events waiting for the app to read them; the reader waits when it is full.
const EVENT_ROOM: usize = 4096;
/// The tail of the agent's stderr kept for an error message.
const STDERR_TAIL: usize = 4096;

/// An agent diffbrew knows how to start through its ACP adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    pub name: &'static str,
    pub program: &'static str,
    /// The models offered for it, smallest first, which is the default: a
    /// name to show and the value its adapter's `model` option takes.
    pub models: &'static [Model],
}

/// A model an agent can run, as its adapter names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Model {
    pub name: &'static str,
    pub id: &'static str,
    /// What it is for, shown beside its name.
    pub hint: &'static str,
}

/// The agents diffbrew looks for, in the order Send runs them.
pub const KINDS: [Kind; 2] = [
    Kind {
        name: "Claude Code",
        program: "claude-agent-acp",
        models: &[
            Model {
                name: "Haiku 5.5",
                id: "claude-haiku-5-5",
                hint: "Fast · default",
            },
            Model {
                name: "Sonnet 5.5",
                id: "claude-sonnet-5-5",
                hint: "Balanced",
            },
            Model {
                name: "Opus 5.5",
                id: "claude-opus-5-5",
                hint: "Most capable",
            },
        ],
    },
    Kind {
        name: "Codex",
        program: "codex-acp",
        models: &[
            Model {
                name: "GPT-6 Luna",
                id: "gpt-6-luna",
                hint: "Fast · default",
            },
            Model {
                name: "GPT-6 Sol",
                id: "gpt-6-sol",
                hint: "Balanced",
            },
            Model {
                name: "GPT-6 Astra",
                id: "gpt-6-astra",
                hint: "Most capable",
            },
        ],
    },
];

/// Folders searched after `PATH`, since an app opened from the Dock or a
/// desktop launcher does not inherit a login shell's `PATH`.
fn fallback_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ];
    if let Some(home) = home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".npm-global/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    dirs
}

/// The first executable `program` in `path` (a `PATH`-style list), else in
/// the usual install folders.
pub fn find_program(program: &str, path: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    path.map(|path| std::env::split_paths(path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(fallback_dirs(home))
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The known agents installed on this computer, with their programs.
pub fn detect() -> Vec<(Kind, PathBuf)> {
    let path = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    KINDS
        .iter()
        .filter_map(|kind| {
            find_program(kind.program, path.as_deref(), home.as_deref()).map(|p| (*kind, p))
        })
        .collect()
}

/// A choice an agent offers when it asks for permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    /// `allow_once`, `allow_always`, `reject_once` or `reject_always`.
    pub kind: String,
}

/// What a turn reports, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A chunk of the agent's message text.
    Text(String),
    /// A tool call started or changed: its title and status.
    Tool { title: String, status: String },
    /// The agent asks to run a tool. Answer with [`Turn::answer`].
    Permission {
        request: Value,
        title: String,
        options: Vec<PermissionOption>,
    },
    /// The agent accepted the prompt and the session is open.
    Started,
    /// The turn ended, with the agent's stop reason (`end_turn`, `cancelled`…).
    Done(String),
    /// The agent could not be started or failed; the turn is over.
    Failed(String),
}

/// One prompt to one agent.
pub struct Turn {
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    session: Arc<Mutex<Option<String>>>,
    pub events: Receiver<Event>,
}

fn write_message(stdin: &Mutex<ChildStdin>, message: &Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    let mut stdin = stdin
        .lock()
        .map_err(|_| std::io::Error::other("agent input lock poisoned"))?;
    stdin.write_all(line.as_bytes())?;
    stdin.flush()
}

/// `PATH` with `program`'s folder first, so an adapter started by a script
/// line such as `#!/usr/bin/env node` finds the runtime installed beside it.
fn path_with(program: &Path) -> Option<OsString> {
    let dir = program.parent()?;
    let rest = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&rest)))
        .ok()
}

impl Turn {
    /// Starts `program` in `cwd` and sends `prompt` once the session opens,
    /// after setting its model to `model` where one is given. An adapter
    /// that does not offer that model fails the turn rather than run another.
    pub fn start(
        program: &Path,
        cwd: &Path,
        model: Option<&str>,
        prompt: String,
    ) -> std::io::Result<Self> {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = path_with(program) {
            command.env("PATH", path);
        }
        let mut child = command.spawn()?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            return Err(std::io::Error::other("agent pipes unavailable"));
        };
        let child = Arc::new(Mutex::new(child));
        let stdin = Arc::new(Mutex::new(stdin));
        let session = Arc::new(Mutex::new(None));
        let (sender, events) = sync_channel(EVENT_ROOM);
        let tail = Arc::new(Mutex::new(Vec::new()));
        {
            let tail = Arc::clone(&tail);
            thread::Builder::new()
                .name("agent-stderr".into())
                .spawn(move || keep_tail(stderr, &tail))?;
        }
        {
            let stdin = Arc::clone(&stdin);
            let session = Arc::clone(&session);
            let child = Arc::clone(&child);
            let cwd = cwd.to_path_buf();
            let model = model.map(str::to_owned);
            thread::Builder::new()
                .name("agent-acp".into())
                .spawn(move || {
                    let mut driver = Driver {
                        stdin,
                        session,
                        sender,
                        cwd,
                        model,
                        prompt: Some(prompt),
                    };
                    let outcome = driver.run(BufReader::new(stdout));
                    let _ = child.lock().map(|mut child| {
                        let _ = child.kill();
                        let _ = child.wait();
                    });
                    let event = match outcome {
                        Ok(reason) => Event::Done(reason),
                        Err(error) => {
                            let tail = tail
                                .lock()
                                .map(|t| String::from_utf8_lossy(&t).trim().to_owned())
                                .unwrap_or_default();
                            let last = tail.lines().last().unwrap_or("").to_owned();
                            Event::Failed(if last.is_empty() {
                                error
                            } else {
                                format!("{error} ({last})")
                            })
                        }
                    };
                    let _ = driver.sender.send(event);
                })?;
        }
        Ok(Self {
            child,
            stdin,
            session,
            events,
        })
    }

    /// Answers a permission request with the chosen option, or `None` to
    /// cancel it.
    pub fn answer(&self, request: &Value, option: Option<&str>) {
        let outcome = match option {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        let _ = write_message(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "id": request, "result": {"outcome": outcome}}),
        );
    }

    /// Asks the agent to stop the turn (`session/cancel`); before the session
    /// opens, stops the agent instead.
    pub fn cancel(&self) {
        let session = self.session.lock().ok().and_then(|s| s.clone());
        match session {
            Some(id) => {
                let _ = write_message(
                    &self.stdin,
                    &json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": id}}),
                );
            }
            None => self.kill(),
        }
    }

    /// Stops the agent process.
    pub fn kill(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.kill();
    }
}

fn keep_tail(mut stderr: impl Read, tail: &Mutex<Vec<u8>>) {
    let mut buf = [0u8; 1024];
    while let Ok(n) = stderr.read(&mut buf) {
        if n == 0 {
            break;
        }
        if let Ok(mut tail) = tail.lock() {
            tail.extend_from_slice(&buf[..n]);
            let excess = tail.len().saturating_sub(STDERR_TAIL);
            tail.drain(..excess);
        }
    }
}

const INITIALIZE: u64 = 0;
const NEW_SESSION: u64 = 1;
const PROMPT: u64 = 2;
const SET_MODEL: u64 = 3;

struct Driver {
    stdin: Arc<Mutex<ChildStdin>>,
    session: Arc<Mutex<Option<String>>>,
    sender: SyncSender<Event>,
    cwd: PathBuf,
    model: Option<String>,
    prompt: Option<String>,
}

impl Driver {
    fn send(&self, event: Event) -> Result<(), String> {
        match self.sender.try_send(event) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(event)) => self
                .sender
                .send(event)
                .map_err(|_| "diffbrew stopped listening".to_owned()),
            Err(TrySendError::Disconnected(_)) => Err("diffbrew stopped listening".to_owned()),
        }
    }

    fn request(&self, id: u64, method: &str, params: Value) -> Result<(), String> {
        write_message(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .map_err(|error| format!("Could not write to the agent: {error}"))
    }

    /// Runs the turn to its end; the stop reason, or why it failed.
    fn run(&mut self, mut stdout: impl BufRead) -> Result<String, String> {
        self.request(
            INITIALIZE,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                "clientInfo": {"name": "diffbrew", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = stdout
                .by_ref()
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)
                .map_err(|error| format!("Could not read from the agent: {error}"))?;
            if read == 0 {
                return Err("The agent exited before the turn ended".to_owned());
            }
            if line.last() != Some(&b'\n') && read as u64 == MAX_LINE {
                return Err("The agent sent a message over 16 MB".to_owned());
            }
            let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                continue; // Adapters may log non-JSON lines; they carry nothing for us.
            };
            if let Some(reason) = self.handle(&message)? {
                return Ok(reason);
            }
        }
    }

    /// Handles one message; the stop reason once the prompt's answer comes.
    fn handle(&mut self, message: &Value) -> Result<Option<String>, String> {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id");
        match (method, id) {
            (Some("session/update"), None) => {
                self.update(&message["params"]["update"])?;
                Ok(None)
            }
            (Some("session/request_permission"), Some(id)) => {
                let params = &message["params"];
                let tool = &params["toolCall"];
                let title = tool["title"]
                    .as_str()
                    .or_else(|| params["title"].as_str())
                    .unwrap_or("The agent asks for permission")
                    .to_owned();
                let options = params["options"]
                    .as_array()
                    .map(|options| {
                        options
                            .iter()
                            .filter_map(|o| {
                                Some(PermissionOption {
                                    id: o["optionId"].as_str()?.to_owned(),
                                    name: o["name"].as_str().unwrap_or("").to_owned(),
                                    kind: o["kind"].as_str().unwrap_or("").to_owned(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.send(Event::Permission {
                    request: id.clone(),
                    title,
                    options,
                })?;
                Ok(None)
            }
            (Some(other), Some(id)) => {
                // A request diffbrew does not serve (files, terminals): it
                // advertised none of them, so it refuses rather than hangs.
                write_message(
                    &self.stdin,
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("{other} is not supported by diffbrew")}}),
                )
                .map_err(|error| format!("Could not write to the agent: {error}"))?;
                Ok(None)
            }
            (None, Some(id)) => self.response(id.as_u64(), message),
            _ => Ok(None),
        }
    }

    fn response(&mut self, id: Option<u64>, message: &Value) -> Result<Option<String>, String> {
        if let Some(error) = message.get("error") {
            let text = error["data"]["details"]
                .as_str()
                .or_else(|| error["message"].as_str())
                .unwrap_or("unknown error");
            if id == Some(SET_MODEL) {
                let model = self.model.as_deref().unwrap_or_default();
                return Err(format!(
                    "The agent's adapter refused the model {model} ({text}); update the adapter or pick another model"
                ));
            }
            return Err(format!("The agent refused the request: {text}"));
        }
        let result = &message["result"];
        match id {
            Some(INITIALIZE) => {
                self.request(
                    NEW_SESSION,
                    "session/new",
                    json!({"cwd": self.cwd, "mcpServers": []}),
                )?;
                Ok(None)
            }
            Some(NEW_SESSION) => {
                let session = result["sessionId"]
                    .as_str()
                    .ok_or("The agent opened no session")?
                    .to_owned();
                if let Ok(mut slot) = self.session.lock() {
                    *slot = Some(session.clone());
                }
                match self.model.take() {
                    Some(model) => {
                        let config = model_option(result)?;
                        self.model = Some(model.clone());
                        self.request(
                            SET_MODEL,
                            "session/set_config_option",
                            json!({"sessionId": session, "configId": config, "value": model}),
                        )?;
                        Ok(None)
                    }
                    None => self.send_prompt(&session).map(|()| None),
                }
            }
            Some(SET_MODEL) => {
                let session = self
                    .session
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone())
                    .unwrap_or_default();
                self.send_prompt(&session).map(|()| None)
            }
            Some(PROMPT) => Ok(Some(
                result["stopReason"]
                    .as_str()
                    .unwrap_or("end_turn")
                    .to_owned(),
            )),
            _ => Ok(None),
        }
    }

    fn send_prompt(&mut self, session: &str) -> Result<(), String> {
        let prompt = self.prompt.take().unwrap_or_default();
        self.request(
            PROMPT,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": prompt}]}),
        )?;
        self.send(Event::Started)
    }

    fn update(&self, update: &Value) -> Result<(), String> {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.send(Event::Text(text.to_owned()))?;
                }
            }
            Some("tool_call" | "tool_call_update") => {
                let title = update["title"].as_str().unwrap_or("");
                let status = update["status"].as_str().unwrap_or("");
                if !title.is_empty() || !status.is_empty() {
                    self.send(Event::Tool {
                        title: title.to_owned(),
                        status: status.to_owned(),
                    })?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// The id of the model option in a `session/new` result. Whether it takes a
/// given model is the adapter's to say: its list can name a model by an alias
/// it also accepts by id (Claude Code lists `haiku` and takes
/// `claude-haiku-5-5`), so `session/set_config_option` is the check, and a
/// refusal fails the turn.
fn model_option(result: &Value) -> Result<String, String> {
    result["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["category"] == "model" || option["id"] == "model")
        .and_then(|option| option["id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| "This agent's adapter does not let diffbrew choose a model".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_model_option_is_found_by_its_category() {
        let result = json!({"configOptions": [
            {"id": "mode", "category": "mode", "type": "select"},
            {"id": "model", "category": "model", "type": "select", "options": [{"value": "haiku"}]}
        ]});
        assert_eq!(model_option(&result), Ok("model".to_owned()));
        assert!(
            model_option(&json!({}))
                .unwrap_err()
                .contains("does not let")
        );
    }

    /// A fake agent in Python: it answers initialize and session/new, asks
    /// for one permission, streams a reply with a `<comment-reply>` block,
    /// and ends the turn with the option it was given as the stop reason.
    const FAKE_AGENT: &str = r#"#!/usr/bin/env python3
import json, sys, os
def send(m):
    sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
print("not json, ignored", flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "initialize":
        assert m["params"]["clientCapabilities"]["terminal"] is False
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"protocolVersion": 1}})
    elif m.get("method") == "session/new":
        assert m["params"]["cwd"] == os.getcwd(), (m["params"]["cwd"], os.getcwd())
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"sessionId": "s1", "configOptions": [{"id": "model", "category": "model", "type": "select", "currentValue": "big", "options": [{"value": "big", "name": "Big"}, {"value": "small", "name": "Small"}]}]}})
    elif m.get("method") == "session/set_config_option":
        if m["params"]["value"] != "small":
            send({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32603, "message": "Internal error", "data": {"details": "Invalid value"}}})
            continue
        assert m["params"] == {"sessionId": "s1", "configId": "model", "value": "small"}, m
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"configOptions": []}})
    elif m.get("method") == "session/prompt":
        prompt_id = m["id"]
        text = m["params"]["prompt"][0]["text"]
        send({"jsonrpc": "2.0", "method": "fs/read_text_file", "id": 90, "params": {}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit a.rs", "status": "pending"}}})
        send({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t1", "title": "Edit a.rs"}, "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}, {"optionId": "no", "name": "Deny", "kind": "reject_once"}]}})
    elif m.get("id") == 90:
        assert "error" in m
    elif m.get("id") == 7:
        choice = m["result"]["outcome"].get("optionId", "cancelled")
        for chunk in ["Got: " + text[:5], "<comment-reply><file>a.rs</file>", "<quote>x</quote><reply>done</reply></comment-reply>"]:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": chunk}}}})
        send({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "end_turn:" + choice}})
"#;

    fn fake(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-agent");
        std::fs::write(&path, FAKE_AGENT).expect("write fake agent");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    fn next(turn: &Turn) -> Event {
        turn.events
            .recv_timeout(Duration::from_secs(20))
            .expect("event in time")
    }

    #[test]
    fn a_model_the_adapter_refuses_fails_the_turn_before_the_prompt() {
        let dir = std::env::temp_dir().join(format!("agents-acp-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let dir = dir.canonicalize().expect("canonical");
        let turn = Turn::start(&fake(&dir), &dir, Some("nope"), "Hello".to_owned()).expect("start");
        match next(&turn) {
            Event::Failed(error) => assert!(
                error.contains("refused the model nope (Invalid value)"),
                "{error}"
            ),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_turn_streams_text_asks_permission_and_ends() {
        let dir = std::env::temp_dir().join(format!("agents-acp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let dir = dir.canonicalize().expect("canonical");
        let turn =
            Turn::start(&fake(&dir), &dir, Some("small"), "Hello agent".to_owned()).expect("start");
        assert_eq!(next(&turn), Event::Started);
        assert_eq!(
            next(&turn),
            Event::Tool {
                title: "Edit a.rs".into(),
                status: "pending".into()
            }
        );
        let Event::Permission {
            request,
            title,
            options,
        } = next(&turn)
        else {
            panic!("permission expected");
        };
        assert_eq!(title, "Edit a.rs");
        assert_eq!(options.len(), 2);
        turn.answer(&request, Some("yes"));
        let mut text = String::new();
        let reason = loop {
            match next(&turn) {
                Event::Text(chunk) => text.push_str(&chunk),
                Event::Done(reason) => break reason,
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(reason, "end_turn:yes");
        assert!(text.starts_with("Got: Hello"));
        let (replies, _) = crate::comments::parse_replies(&text);
        assert_eq!(replies.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_program_fails_to_start() {
        let missing = Path::new("/nonexistent/diffbrew-agent");
        assert!(Turn::start(missing, Path::new("/"), None, String::new()).is_err());
    }

    #[test]
    fn an_agent_that_exits_early_fails_the_turn() {
        let turn = Turn::start(
            Path::new("/usr/bin/true"),
            Path::new("/"),
            None,
            String::new(),
        )
        .expect("start");
        assert!(matches!(next(&turn), Event::Failed(_)));
    }

    #[test]
    fn programs_are_found_on_path_then_in_install_folders() {
        let dir = std::env::temp_dir().join(format!("agents-find-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let program = fake(&dir);
        let found = find_program("fake-agent", Some(dir.as_os_str()), None);
        assert_eq!(found, Some(program));
        assert_eq!(find_program("fake-agent", None, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
