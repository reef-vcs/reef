//! `reef schema` (R2.24): offline, its parts and names, and every
//! command's output checked against the schema it publishes. Tests are
//! numbered as the brief numbers them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use reef_daemon::testing::{
    SyntheticRepo, TestDaemon, init_synthetic_repo, no_automatic_snapshots, short_tmp,
};
use reef_testing::synth::Preset;
use serde_json::{Value, json};

/// `reef` with a clean environment and `state` as its state directory.
fn reef_in(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reef"));
    for var in [
        "REEF_SOCKET",
        "REEF_CONFIG",
        "REEF_LOG",
        "RUST_LOG",
        "REEF_OUTPUT",
        "REEF_WORKSPACE",
        "REEF_AGENT",
        "REEF_MODEL",
        "REEF_TASK",
        "AI_AGENT",
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "REEF_REMOTE",
    ] {
        command.env_remove(var);
    }
    command.env("REEF_STATE_DIR", state);
    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[track_caller]
fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&stdout(output)).unwrap_or_else(|e| panic!("{e}: {}", stdout(output)))
}

// 8
#[test]
fn schema_runs_offline() {
    let tmp = tempfile::Builder::new()
        .prefix("reef-")
        .tempdir_in(short_tmp())
        .unwrap();
    let state = tmp.path().join("state");
    let run = |args: &[&str]| {
        let output = reef_in(&state)
            .arg("--no-autostart")
            .args(args)
            .output()
            .unwrap();
        common::schema::check(args, &output);
        output
    };
    // On a pipe: one compact object and a newline; pretty with -o json.
    let piped = run(&["schema"]);
    let text = stdout(&piped);
    assert!(
        text.ends_with("}\n") && text.lines().count() == 1,
        "not compact"
    );
    let document: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(document["reef"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(document["reef"]["api_revision"], reef_api::API_REVISION);
    assert!(stdout(&run(&["schema", "-o", "json"])).lines().count() > 1);
    assert!(!state.exists(), "reef schema made a state directory");
    // Names select, as clap resolves them.
    let one = json(&run(&["schema", "cli", "ws", "list"]));
    let alias = json(&run(&["schema", "cli", "workspace", "ls"]));
    assert_eq!(one, alias);
    assert_eq!(one["cli"]["commands"].as_array().unwrap().len(), 1);
    assert!(one.get("mcp").is_none() && one.get("api").is_none());
    let defs: Vec<&String> = one["$defs"].as_object().unwrap().keys().collect();
    assert!(
        defs.iter().any(|name| *name == "brief.Workspace"),
        "{defs:?}"
    );
    assert!(
        !defs.iter().any(|name| name.starts_with("reef.api")),
        "{defs:?}"
    );
    let tool = json(&run(&["schema", "mcp", "get_status"]));
    assert_eq!(tool["mcp"]["tools"].as_array().unwrap().len(), 1);
    assert!(tool["mcp"]["tools"][0]["outputSchema"].is_object());
    let service = json(&run(&["schema", "api", "WorkspaceService"]));
    let full = json(&run(&["schema", "api", "reef.api.v1.WorkspaceService"]));
    assert_eq!(service, full);
    assert_eq!(service["api"]["services"].as_object().unwrap().len(), 1);
    let message = json(&run(&["schema", "api", "Workspace"]));
    assert_eq!(
        message["api"]["schema"]["$ref"],
        "#/$defs/reef.api.v1.Workspace"
    );
    // An unknown name: not_found, and a `next` that runs.
    let output = run(&["schema", "cli", "nope"]);
    assert_eq!(output.status.code(), Some(3));
    let error: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(error["error"]["reason"], "SCHEMA_NAME_NOT_FOUND");
    assert_eq!(error["error"]["next"], json!(["reef", "schema", "cli"]));
    assert!(run(&["schema", "cli"]).status.success());
    // The descriptor set, byte for byte (not JSON, so not checked).
    let set = reef_in(&state)
        .args(["--no-autostart", "schema", "--descriptor-set"])
        .output()
        .unwrap();
    assert!(set.status.success());
    assert_eq!(set.stdout, reef_api::FILE_DESCRIPTOR_SET);
    // A remote is ignored: the document describes this binary.
    let remote = run(&["--remote", "nowhere", "schema"]);
    assert_eq!(json(&remote), document);
    assert!(!state.exists());
}

// R3.01 test 17: the evidence format, offline, from the binary.
#[test]
fn schema_evidence_part() {
    let tmp = tempfile::Builder::new()
        .prefix("reef-")
        .tempdir_in(short_tmp())
        .unwrap();
    let state = tmp.path().join("state");
    let output = reef_in(&state)
        .args(["--no-autostart", "schema", "evidence"])
        .output()
        .unwrap();
    let document = json(&output);
    assert!(!state.exists(), "offline");
    for part in ["cli", "mcp", "api"] {
        assert!(document.get(part).is_none(), "{part}");
    }
    let evidence = &document["evidence"];
    assert_eq!(evidence["predicate_type"], "urn:reef-vcs:evidence:v1");
    assert_eq!(evidence["payload_type"], "application/vnd.in-toto+json");
    assert_eq!(evidence["format"], 1);
    let defs = document["$defs"].as_object().unwrap();
    for (member, name) in [
        ("statement", "evidence.Statement"),
        ("predicate", "evidence.Predicate"),
        ("envelope", "evidence.Envelope"),
        ("session_key_statement", "evidence.SessionKeyStatement"),
        ("session_key_predicate", "evidence.SessionKeyPredicate"),
        ("provenance_statement", "evidence.ProvenanceStatement"),
        ("provenance_predicate", "evidence.ProvenancePredicate"),
    ] {
        assert_eq!(evidence[member]["$ref"], format!("#/$defs/{name}"));
        assert!(defs.contains_key(name), "{name}: {defs:?}");
    }
    assert!(
        defs.keys().all(|name| name.starts_with("evidence.")),
        "{:?}",
        defs.keys()
    );
    assert_eq!(
        evidence["session_key_predicate_type"],
        "urn:reef-vcs:session-key:v1"
    );
    // One member by name.
    let output = reef_in(&state)
        .args(["--no-autostart", "schema", "evidence", "envelope"])
        .output()
        .unwrap();
    let one = json(&output);
    assert!(one["evidence"].get("statement").is_none());
    assert!(one["$defs"].get("evidence.Envelope").is_some());
    assert!(one["$defs"].get("evidence.Predicate").is_none());
    // The whole document carries the part too.
    let output = reef_in(&state)
        .args(["--no-autostart", "schema"])
        .output()
        .unwrap();
    let whole = json(&output);
    assert_eq!(whole["evidence"], document["evidence"]);
}

/// Commands test 9 does not run, and why. Each is still covered by the
/// unit tests of its inputs and row, and some by other tests' checks.
const NOT_RUN: &[(&[&str], &str)] = &[
    (
        &["identity", "passkey", "approve"],
        "needs a paired phone's pending passkey request; tests/devices.rs resolves one on the socket",
    ),
    (
        &["repo", "export"],
        "needs a repository on the Reef backend; tests/export.rs checks every output it prints",
    ),
    (
        &["daemon", "run"],
        "replaces the process that hosts the test daemon",
    ),
    (
        &["daemon", "start"],
        "would start a second daemon; tests/cli.rs checks it",
    ),
    (&["daemon", "stop"], "would signal this process"),
    (
        &["landing", "push"],
        "needs a git remote; tests/vcs.rs landing_push_cli checks its outputs",
    ),
    (&["restore"], "needs the daemon stopped"),
    (&["store", "build"], "needs a store spec and a build"),
    (&["symbols", "upload"], "needs a SCIP index"),
    (
        &["presence", "hook", "edit"],
        "reads a hook event on stdin; tests/presence.rs runs it, checked against its row",
    ),
    (
        &["presence", "hook", "end"],
        "reads a hook event on stdin; tests/presence.rs runs it, checked against its row",
    ),
    (
        &["remote", "add"],
        "needs a client profile directory and a token on stdin",
    ),
    (&["remote", "remove"], "needs a saved profile"),
    (&["mcp"], "prints the MCP protocol, not JSON output"),
    (
        &["publish"],
        "needs a git remote and a daemon identity; tests/vcs.rs publish_cli checks its output against the row",
    ),
    (
        &["rebase"],
        "fetches from a git remote; tests/vcs.rs rebase_cli checks its outputs against the row",
    ),
    (
        &["fetch"],
        "needs a git remote; tests/vcs.rs rebase_cli checks its output against the row",
    ),
    (&["completions"], "prints a shell script"),
    (
        &["executor", "run"],
        "serves jobs until stopped; reef-executor's tests run it, and tests/vcs.rs executor_cli checks its lines against the row",
    ),
    (
        &["executor", "check"],
        "runs the sandbox's probes, which a Seatbelt runner refuses; tests/vcs.rs executor_cli checks it against its row",
    ),
];

/// Points `main` at the root commit of the repository at `root`, as `jj
/// bookmark set main -r 'root()'` would.
fn set_main(root: &Path) {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;
    use jj_lib::repo::Repo as _;
    let settings = reef_daemon::testing::test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    let repo = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
    let mut tx = repo.start_transaction();
    let root_commit = tx.repo().store().root_commit_id().clone();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(root_commit));
    pollster::block_on(tx.commit("bookmark set")).unwrap();
}

/// Runs `reef` command lines against one daemon, checks each one's stdout
/// against its schema, and records which commands ran.
struct Script {
    state: PathBuf,
    ran: BTreeSet<Vec<String>>,
}

impl Script {
    async fn run(&mut self, dir: &Path, args: &[&str]) -> Output {
        let mut command = reef_in(&self.state);
        command.current_dir(dir).arg("--no-autostart").args(args);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "reef {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        common::schema::check(args, &output);
        let entry = common::schema::command_of(args).unwrap();
        self.ran
            .insert(serde_json::from_value(entry["command"].clone()).unwrap());
        output
    }

    /// A watch (`op watch`, `presence watch`) while `trigger` makes an
    /// event, in `form` (`json` or `brief`): its lines, checked.
    async fn watch(&mut self, dir: &Path, form: &str, args: &[&str], trigger: &[&str]) -> Vec<u8> {
        let mut command = reef_in(&self.state);
        let mut line = vec!["-o", form];
        line.extend_from_slice(args);
        line.extend(["--for", "4"]);
        command.current_dir(dir).arg("--no-autostart").args(&line);
        let watching = tokio::task::spawn_blocking(move || command.output().unwrap());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        self.run(dir, trigger).await;
        let output = watching.await.unwrap();
        assert!(output.status.success(), "reef {line:?}: {output:?}");
        assert!(!output.stdout.is_empty(), "reef {line:?} saw nothing");
        common::schema::check(&line, &output);
        let entry = common::schema::command_of(&line).unwrap();
        self.ran
            .insert(serde_json::from_value(entry["command"].clone()).unwrap());
        output.stdout
    }

    /// With `-o json`, then on a pipe; the JSON form's value.
    async fn both(&mut self, dir: &Path, args: &[&str]) -> Value {
        let mut with_json = vec!["-o", "json"];
        with_json.extend_from_slice(args);
        let value = json(&self.run(dir, &with_json).await);
        self.run(dir, args).await;
        value
    }

    /// With `-o json` only.
    async fn json(&mut self, dir: &Path, args: &[&str]) -> Value {
        let mut with_json = vec!["-o", "json"];
        with_json.extend_from_slice(args);
        json(&self.run(dir, &with_json).await)
    }
}

/// A daemon with its remote listener on a loopback port, for `remote
/// show` and the token commands.
async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        config.file.remote.enabled = true;
        "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
        config.file.remote.names = vec!["localhost".to_owned()];
        "https://localhost:7470".clone_into(&mut config.file.remote.origin);
        no_automatic_snapshots(config);
        // A floor, for the disk's not-ok shapes (#272); free space is the
        // test's, below.
        config.file.disk.floor = reef_daemon::config::DiskAmount::Auto;
    })
    .await;
    daemon
        .handle
        .state()
        .manager
        .disk()
        .set_free_for_tests(Some(1 << 43));
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon.handle.state().remote.bound_addr().is_none() {
        assert!(Instant::now() < deadline, "the remote listener never bound");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (daemon, repo)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

// 9
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one script, in the order it runs")]
async fn outputs_match_their_schemas() {
    let (daemon, repo) = fixture().await;
    // `config show` runs this build's `reef-daemon` (R2.05).
    common::daemon_bin();
    let mut script = Script {
        state: daemon.state_dir().to_owned(),
        ran: BTreeSet::new(),
    };
    let root = repo.root.clone();

    // Workspaces.
    let a = script
        .json(&root, &["ws", "create", "--purpose", "schema"])
        .await;
    let a_id = text(&a["id"]);
    let a_dir = PathBuf::from(text(&a["path"]));
    let a_change = text(&a["change_id"]);
    let b = json(&script.run(&root, &["-o", "json", "ws", "create"]).await);
    script.run(&root, &["ws", "create"]).await;
    let c = script.json(&root, &["ws", "create"]).await;
    script.both(&root, &["ws", "list"]).await;
    script.both(&root, &["ws", "map"]).await;
    script.both(&root, &["ws", "inspect", &a_id]).await;
    std::fs::create_dir_all(a_dir.join("py")).unwrap();
    std::fs::write(a_dir.join("py/a.py"), "def f():\n    return 1\n\nf()\n").unwrap();
    std::fs::write(a_dir.join("notes.txt"), "one\ntwo\n").unwrap();
    script.both(&root, &["ws", "snapshot", &a_id]).await;
    script.both(&root, &["ws", "env", &a_id]).await;
    script.both(&root, &["ws", "renew", &a_id]).await;
    script
        .json(
            &root,
            &["ws", "move", &text(&b["id"]), "--new-on", &a_change],
        )
        .await;
    script
        .run(
            &root,
            &["ws", "move", &text(&c["id"]), "--new-on", &a_change],
        )
        .await;

    // An overlap (#263): another workspace changes `notes.txt` too, so
    // `status`, `ws inspect` and `here` carry `overlaps`.
    let other = script.json(&root, &["ws", "create"]).await;
    std::fs::write(
        PathBuf::from(text(&other["path"])).join("notes.txt"),
        "other\n",
    )
    .unwrap();
    script
        .run(&root, &["ws", "snapshot", &text(&other["id"])])
        .await;
    let inspected = script.json(&root, &["ws", "inspect", &a_id]).await;
    assert_eq!(
        inspected["overlaps"][0]["workspace_id"], other["id"],
        "{inspected}"
    );
    script.both(&root, &["ws", "inspect", &a_id]).await;

    // The VCS commands, inside the workspace.
    script.both(&a_dir, &["status"]).await;
    script.both(&a_dir, &["log"]).await;
    script.both(&a_dir, &["show"]).await;
    script.both(&a_dir, &["diff"]).await;
    script.both(&a_dir, &["diff", "--stat"]).await;
    let described = script
        .both(&a_dir, &["describe", "-m", "schema test"])
        .await;
    let op = text(&described["operation"]["id"]);
    // #126: the views of a read at a named operation.
    script.both(&a_dir, &["status", "--at-op", &op]).await;
    script.both(&a_dir, &["diff", "--at-op", &op]).await;
    let last = script.json(&a_dir, &["describe", "-m", "to undo"]).await;
    script
        .json(&a_dir, &["undo", &text(&last["operation"]["id"])])
        .await;
    script.both(&a_dir, &["op", "log"]).await;
    script.both(&a_dir, &["op", "show", &op]).await;
    script
        .watch(
            &a_dir,
            "json",
            &["op", "watch"],
            &["describe", "-m", "watched"],
        )
        .await;
    script
        .watch(
            &a_dir,
            "brief",
            &["op", "watch"],
            &["describe", "-m", "again"],
        )
        .await;
    let child = script
        .json(&root, &["ws", "create", "--new-on", &a_change])
        .await;
    script
        .json(&a_dir, &["abandon", &text(&child["change_id"])])
        .await;
    // The lifecycle (R3.09), with `main` on the root commit as `jj
    // bookmark set` would put it, so proposals have a destination.
    set_main(&root);
    // `main` is the root commit, so `@`'s stack is the repository's whole
    // history: these propose the change alone (R3.10).
    script
        .both(&a_dir, &["propose", "--only", "-m", "schema test"])
        .await;
    script.both(&a_dir, &["proposal", "list"]).await;
    script.both(&a_dir, &["proposal", "show"]).await;
    script.both(&a_dir, &["proposal", "withdraw"]).await;
    script.json(&a_dir, &["propose", "--only"]).await;
    script.both(&a_dir, &["proposal", "decline", "@"]).await;
    script.json(&a_dir, &["propose", "--only"]).await;
    let replacement = script
        .json(&root, &["ws", "create", "--new-on", &a_change])
        .await;
    script
        .both(
            &a_dir,
            &[
                "proposal",
                "supersede",
                "@",
                "--by",
                &text(&replacement["commit_id"]),
            ],
        )
        .await;
    // The landing service (R3.13): a change on `main`, which now holds a
    // policy that allows it, proposed and landed.
    common::set_main_with_policy(&root);
    let lander = script
        .json(&root, &["ws", "create", "--new-on", "main"])
        .await;
    let lander_dir = PathBuf::from(text(&lander["path"]));
    std::fs::write(lander_dir.join("landed.txt"), "landed\n").unwrap();
    script.json(&lander_dir, &["propose"]).await;
    script.json(&lander_dir, &["land"]).await;
    script.both(&lander_dir, &["landing", "list"]).await;
    script
        .both(&lander_dir, &["landing", "list", "--queue"])
        .await;
    script.both(&lander_dir, &["landing", "show", "@-"]).await;
    // Stacks (R3.10): two changes on `main`, proposed and landed from the
    // upper one.
    let bottom = script
        .json(&root, &["ws", "create", "--new-on", "main"])
        .await;
    let bottom_dir = PathBuf::from(text(&bottom["path"]));
    std::fs::write(bottom_dir.join("bottom.txt"), "bottom\n").unwrap();
    // Proposed alone and withdrawn: proposing takes the workspace's
    // snapshot first. A stack's proposal above does not put a withdrawn
    // change back (R3.11); proposing it alone does.
    script.json(&bottom_dir, &["propose", "--only"]).await;
    script
        .json(&bottom_dir, &["proposal", "withdraw", "--stack"])
        .await;
    script.json(&bottom_dir, &["propose", "--only"]).await;
    let upper = script
        .json(
            &root,
            &["ws", "create", "--new-on", &text(&bottom["change_id"])],
        )
        .await;
    let upper_dir = PathBuf::from(text(&upper["path"]));
    std::fs::write(upper_dir.join("upper.txt"), "upper\n").unwrap();
    script.both(&upper_dir, &["propose"]).await;
    script.both(&upper_dir, &["proposal", "show"]).await;
    script.json(&upper_dir, &["land"]).await;
    script.both(&upper_dir, &["landing", "show", "@-"]).await;
    let head = script.json(&root, &["show", "main"]).await;
    script
        .json(&root, &["revert", &text(&head["commit_id"]), "--propose"])
        .await;
    // Comments and instructions (R3.12), on a draft of its own (the earlier
    // change was superseded, and takes no instruction): each command once
    // in JSON and once in brief; a second move to the same state records
    // nothing.
    let commenter = script
        .json(&root, &["ws", "create", "--new-on", &a_change])
        .await;
    let c_dir = PathBuf::from(text(&commenter["path"]));
    std::fs::write(c_dir.join("commented.txt"), "c\n").unwrap();
    script
        .both(&c_dir, &["comment", "add", "-m", "a note"])
        .await;
    let written = script
        .json(&c_dir, &["comment", "add", "--instruction", "-m", "do it"])
        .await;
    let first = text(&written["comment"]["id"]);
    script.both(&c_dir, &["comment", "list"]).await;
    script.both(&c_dir, &["comment", "show", &first]).await;
    script.both(&c_dir, &["comment", "confirm", &first]).await;
    script.both(&c_dir, &["comment", "next", "--start"]).await;
    script
        .both(&c_dir, &["comment", "done", &first, "-m", "did it"])
        .await;
    let written = script
        .json(&c_dir, &["comment", "add", "--instruction", "-m", "again"])
        .await;
    let second = text(&written["comment"]["id"]);
    script.json(&c_dir, &["comment", "confirm", &second]).await;
    script.json(&c_dir, &["comment", "next"]).await;
    script.both(&c_dir, &["comment", "release", &second]).await;
    script.json(&c_dir, &["comment", "next"]).await;
    script.both(&c_dir, &["comment", "start", &second]).await;
    script
        .both(&c_dir, &["comment", "fail", &second, "-m", "could not"])
        .await;
    let written = script
        .json(
            &c_dir,
            &["comment", "add", "--instruction", "-m", "never mind"],
        )
        .await;
    let third = text(&written["comment"]["id"]);
    script.both(&c_dir, &["comment", "cancel", &third]).await;
    // R3.46: a runner claims the instruction a webhook named by id.
    let written = script
        .json(
            &c_dir,
            &["comment", "add", "--instruction", "-m", "by webhook"],
        )
        .await;
    let by_webhook = text(&written["comment"]["id"]);
    script
        .json(&c_dir, &["comment", "confirm", &by_webhook])
        .await;
    script
        .both(
            &c_dir,
            &["comment", "next", "--id", &by_webhook, "--webhook"],
        )
        .await;
    // Help requests (R3.32): asked once per session, answered from outside
    // the asking workspace (from inside, it would answer itself), listed,
    // and withdrawn; a second withdrawal records nothing.
    let ask = |session: &'static str| {
        vec![
            "ask",
            "-m",
            "Which config format?",
            "--tried",
            "read docs/config.md",
            "--question",
            "TOML or YAML?",
            "--reason",
            "decision",
            "--client-session",
            session,
        ]
    };
    let asked = script.json(&c_dir, &ask("asker-1")).await;
    let first_help = text(&asked["comment"]["id"]);
    script.run(&c_dir, &ask("asker-2")).await;
    let asked = script.json(&c_dir, &ask("asker-3")).await;
    let third_help = text(&asked["comment"]["id"]);
    // The inbox (R3.33) lists the open help requests as needing a person.
    let inbox = script.both(&root, &["inbox"]).await;
    let needs = inbox["needs_you_now"].as_array().unwrap();
    assert!(
        needs.iter().filter(|item| item["reason"] == "help").count() >= 3,
        "{inbox}"
    );
    // `inbox watch` (#372) prints the inbox, then the next help request.
    let watched = script
        .watch(&c_dir, "json", &["inbox", "watch"], &ask("asker-4"))
        .await;
    let lines: Vec<Value> = String::from_utf8(watched)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // Other inbox kinds (a proposal, a pair) may legitimately be news from
    // concurrent work; this asserts the asker's help request is.
    let new_help: BTreeSet<&str> = lines
        .iter()
        .flat_map(|line| line["new"].as_array().unwrap())
        .filter_map(Value::as_str)
        .filter(|key| key.starts_with("help:"))
        .collect();
    assert_eq!(
        new_help.len(),
        1,
        "only asker-4's help request is news: {lines:#?}"
    );
    let help_key = *new_help.first().unwrap();
    let raised = lines
        .iter()
        .flat_map(|line| line["items"].as_array().unwrap())
        .find(|item| item["key"].as_str() == Some(help_key))
        .map(|item| item["raised"].as_u64().unwrap());
    assert!(raised.is_some_and(|raised| raised > 0), "{lines:#?}");
    script
        .watch(&c_dir, "brief", &["inbox", "watch"], &ask("asker-5"))
        .await;
    script
        .both(&root, &["comment", "answer", &first_help, "-m", "TOML"])
        .await;
    script
        .both(
            &c_dir,
            &["comment", "list", "--kind", "help", "--help-state", "open"],
        )
        .await;
    script
        .both(&c_dir, &["comment", "withdraw", &third_help])
        .await;
    // Its batch (R3.14).
    script.both(&lander_dir, &["landing", "batches"]).await;
    script.both(&lander_dir, &["landing", "batch", "@-"]).await;
    // No destination pushes here (R3.17): an empty list.
    script.both(&lander_dir, &["landing", "pushes"]).await;
    script.both(&a_dir, &["history", "notes.txt"]).await;
    script.both(&a_dir, &["file", "list"]).await;
    script.json(&a_dir, &["file", "read", "notes.txt"]).await;
    script
        .run(&a_dir, &["-o", "brief", "file", "read", "notes.txt"])
        .await;
    script
        .both(&a_dir, &["symbols", "index", "--wait", "5m"])
        .await;
    script.both(&a_dir, &["symbols", "list", "py/a.py"]).await;
    script.both(&a_dir, &["symbols", "search", "f"]).await;
    script.both(&a_dir, &["explain", "notes.txt"]).await;
    script.both(&a_dir, &["explain", "--symbol", "f"]).await;
    script.both(&a_dir, &["diff", "--symbols"]).await;
    // Evidence (R3.01): keys, then evidence on the workspace's tree.
    let key = daemon.tmp.path().join("evidence.pem");
    let key_text = key.to_str().unwrap();
    script
        .json(&root, &["evidence", "key", "generate", key_text])
        .await;
    let second_key = daemon.tmp.path().join("evidence-2.pem");
    script
        .run(
            &root,
            &["evidence", "key", "generate", second_key.to_str().unwrap()],
        )
        .await;
    let added = script
        .both(
            &a_dir,
            &[
                "evidence", "add", "--kind", "test", "--result", "pass", "--key", key_text,
            ],
        )
        .await;
    let evidence_id = text(&added["evidence"]["id"]);
    script.both(&a_dir, &["evidence", "list", "-r", "@"]).await;
    script
        .both(&a_dir, &["evidence", "show", &evidence_id[..8]])
        .await;
    // R3.04: an edit on disk, declared over, so `@` has a record.
    std::fs::write(a_dir.join("provenance.txt"), "p\n").unwrap();
    script
        .both(&a_dir, &["provenance", "declare", "--task", "T-1"])
        .await;
    script
        .both(&a_dir, &["provenance", "list", "--change", "@"])
        .await;
    script.both(&a_dir, &["provenance", "show"]).await;
    // R3.07: a starter policy, checked offline and over an input, and
    // evaluated over `@` from its file.
    let policy_dir = daemon.tmp.path().join("policy");
    std::fs::create_dir_all(&policy_dir).unwrap();
    script.json(&policy_dir, &["policy", "init"]).await;
    script
        .run(&policy_dir, &["policy", "init", "--stdout"])
        .await;
    script.both(&policy_dir, &["policy", "check"]).await;
    let policy_input = policy_dir.join("input.json");
    std::fs::write(&policy_input, r#"{"change": {"paths": ["a.txt"]}}"#).unwrap();
    script
        .both(
            &policy_dir,
            &["policy", "check", "--input", policy_input.to_str().unwrap()],
        )
        .await;
    let policy_file = policy_dir.join("reef-policy.toml");
    script
        .both(
            &a_dir,
            &[
                "policy",
                "eval",
                "--policy-file",
                policy_file.to_str().unwrap(),
            ],
        )
        .await;
    // R3.08: the same file simulated over `@` and its parent, beside
    // `@`'s own policy.
    script
        .both(
            &a_dir,
            &[
                "policy",
                "simulate",
                "--policy-file",
                policy_file.to_str().unwrap(),
                "-r",
                "::@ ~ root()",
                "--baseline-revision",
                "@",
                "--evaluations",
            ],
        )
        .await;
    // R3.05: a job, deduplicated, listed, shown and cancelled.
    let submitted = script
        .json(
            &a_dir,
            &["job", "submit", "--kind", "test", "--target", "a"],
        )
        .await;
    script
        .run(
            &a_dir,
            &["job", "submit", "--kind", "test", "--target", "a"],
        )
        .await;
    let job_id = text(&submitted["job"]["id"]);
    script.both(&a_dir, &["job", "list"]).await;
    script.both(&a_dir, &["job", "list", "--queue"]).await;
    script.both(&a_dir, &["job", "show", &job_id]).await;
    script.both(&a_dir, &["job", "cancel", &job_id]).await;
    script
        .both(&a_dir, &["evidence", "list", "--job", &job_id])
        .await;
    script
        .run(&a_dir, &["evidence", "show", &evidence_id, "--envelope"])
        .await;
    // Artifacts (R3.02): upload, show, and read in each form.
    let log = daemon.tmp.path().join("schema.log");
    std::fs::write(&log, "ok 1\n").unwrap();
    let uploaded = script
        .both(
            &a_dir,
            &["evidence", "artifact", "upload", log.to_str().unwrap()],
        )
        .await;
    let sha = text(&uploaded[0]["artifact"]["sha256"]);
    script
        .both(&a_dir, &["evidence", "artifact", "show", &sha[..8]])
        .await;
    script
        .json(&a_dir, &["evidence", "artifact", "read", &sha])
        .await;
    script
        .run(
            &a_dir,
            &["-o", "brief", "evidence", "artifact", "read", &sha],
        )
        .await;
    script
        .run(&a_dir, &["evidence", "artifact", "read", &sha])
        .await;
    // Identities and session keys (R3.03): the ten commands, and
    // evidence signed with a session key.
    script
        .json(&root, &["identity", "create", "schema-ci", "--kind", "ci"])
        .await;
    script
        .run(
            &root,
            &["identity", "create", "schema-person", "--kind", "person"],
        )
        .await;
    script.both(&root, &["identity", "list"]).await;
    script.both(&root, &["identity", "show"]).await;
    let issued = script
        .both(
            &root,
            &["identity", "session", "issue", "--actor", "executor"],
        )
        .await;
    let key_id = text(&issued["key"]["key_id"]);
    script.both(&root, &["identity", "session", "list"]).await;
    script
        .both(&root, &["identity", "session", "show", &key_id[..8]])
        .await;
    script
        .both(&root, &["identity", "session", "revoke", &key_id])
        .await;
    script.both(&root, &["identity", "authority", "show"]).await;
    let rotated = script
        .json(&root, &["identity", "authority", "rotate"])
        .await;
    let retired = text(&rotated["retired"]["key_id"]);
    script
        .both(&root, &["identity", "authority", "revoke", &retired])
        .await;
    // R3.42: OIDC matches (keyless signing itself is `vcs::keyless_cli`'s,
    // against the fake Fulcio and Rekor, with the schema checked there).
    // A second add of one pair is refused, so `json` runs it once, and
    // `run` (brief) adds another subject.
    script
        .run(
            &root,
            &[
                "identity",
                "oidc",
                "add",
                "schema-ci",
                "--issuer",
                "https://token.actions.githubusercontent.com",
                "--subject",
                "https://github.com/o/r/.github/workflows/brief.yml@refs/heads/main",
            ],
        )
        .await;
    let added = script
        .json(
            &root,
            &[
                "identity",
                "oidc",
                "add",
                "schema-ci",
                "--issuer",
                "https://token.actions.githubusercontent.com",
                "--subject",
                "https://github.com/o/r/.github/workflows/schema.yml@refs/heads/main",
            ],
        )
        .await;
    let match_id = text(&added["id"]);
    script
        .both(&root, &["identity", "oidc", "revoke", &match_id])
        .await;
    script
        .both(&root, &["identity", "revoke", "schema-ci"])
        .await;
    let signed = script
        .both(
            &a_dir,
            &["evidence", "add", "--kind", "build", "--result", "pass"],
        )
        .await;
    script
        .both(
            &a_dir,
            &["evidence", "show", &text(&signed["evidence"]["id"])[..8]],
        )
        .await;
    script.both(&a_dir, &["here"]).await;
    script.both(&root, &["here"]).await;
    // The disk's shapes when its level is not `ok` (#272): `here`'s
    // `disk_status` and `disk`, and `ws list`'s brief `disk`.
    let disk = daemon.handle.state().manager.disk();
    disk.set_free_for_tests(Some(0));
    script.both(&a_dir, &["here"]).await;
    script.both(&root, &["ws", "list"]).await;
    script.both(&root, &["daemon", "status"]).await;
    disk.set_free_for_tests(Some(1 << 43));

    // Presence.
    let reported = script
        .json(&a_dir, &["presence", "report", "checking schemas"])
        .await;
    script.run(&a_dir, &["presence", "report", "again"]).await;
    script
        .watch(
            &a_dir,
            "json",
            &["presence", "watch"],
            &["presence", "report", "x"],
        )
        .await;
    script
        .watch(
            &a_dir,
            "brief",
            &["presence", "watch"],
            &["presence", "report", "y"],
        )
        .await;
    script
        .json(&a_dir, &["presence", "clear", &text(&reported["id"])])
        .await;

    // Repositories, stores, the daemon, the web UI.
    script.both(&root, &["repo", "list"]).await;
    let other = daemon.tmp.path().join("other");
    init_synthetic_repo(&other, Preset::Small);
    let other_text = other.to_str().unwrap();
    script.json(&root, &["repo", "register", other_text]).await;
    script.json(&root, &["repo", "forget", other_text]).await;
    script.both(&root, &["repo", "migrate", "--check"]).await;
    script.both(&root, &["store", "list"]).await;
    script.both(&root, &["daemon", "status"]).await;
    script.both(&root, &["ui", "--print"]).await;
    // R3.43: passkeys are registered only in a browser; these read and
    // reset the empty set.
    script.both(&root, &["identity", "passkey", "list"]).await;
    script
        .json(&root, &["identity", "passkey", "add", "--print-url"])
        .await;
    let me = script.json(&root, &["identity", "show"]).await;
    script
        .both(&root, &["identity", "passkey", "reset", &text(&me["name"])])
        .await;
    let dest = daemon.tmp.path().join("backup");
    script
        .json(&root, &["backup", dest.to_str().unwrap()])
        .await;

    // The remote listener and its tokens.
    script.both(&root, &["remote", "show"]).await;
    script.both(&root, &["remote", "pair", "phone"]).await;
    script.both(&root, &["remote", "list"]).await;
    script
        .json(&root, &["remote", "token", "create", "one"])
        .await;
    script
        .run(&root, &["remote", "token", "create", "two"])
        .await;
    script.both(&root, &["remote", "token", "list"]).await;
    script
        .json(&root, &["remote", "token", "rotate", "one"])
        .await;
    script
        .run(&root, &["remote", "token", "rotate", "one"])
        .await;
    script
        .json(&root, &["remote", "token", "revoke", "one"])
        .await;
    script
        .run(&root, &["remote", "token", "revoke", "two"])
        .await;

    // Commands that print text by default.
    script.json(&root, &["guide"]).await;
    script.run(&root, &["-o", "brief", "guide"]).await;
    script.json(&root, &["init", "--print"]).await;
    script.json(&root, &["init"]).await;
    script.run(&root, &["init", "--print"]).await;
    script.json(&root, &["config", "show"]).await;
    script
        .run(&root, &["-o", "json", "ws", "run", "--", "true"])
        .await;
    script
        .run(&root, &["-o", "brief", "ws", "run", "--", "true"])
        .await;
    script.both(&root, &["schema", "cli", "status"]).await;
    // The provider contract (R2.26), without a holder: no follower.
    let provided = script
        .json(&root, &["ws", "provider", "create", "--name", "schema-p"])
        .await;
    let provided_id = text(&provided["workspace_id"]);
    script
        .run(&root, &["ws", "provider", "create", "--name", "schema-p"])
        .await;
    script
        .both(
            &root,
            &["ws", "provider", "attach", "--workspace", &provided_id],
        )
        .await;
    script
        .json(
            &root,
            &["ws", "provider", "release", "--workspace", &provided_id],
        )
        .await;
    script
        .run(
            &root,
            &["ws", "provider", "release", "--workspace", &provided_id],
        )
        .await;

    // R3.25: a conflict a rebase made outside the daemon, listed and shown.
    let left = script.json(&root, &["ws", "create"]).await;
    let right = script.json(&root, &["ws", "create"]).await;
    let (left_dir, right_dir) = (
        PathBuf::from(text(&left["path"])),
        PathBuf::from(text(&right["path"])),
    );
    std::fs::write(left_dir.join("conflict.txt"), "one\nleft\n").unwrap();
    std::fs::write(right_dir.join("conflict.txt"), "one\nright\n").unwrap();
    let left_commit = text(
        &script
            .json(&root, &["ws", "snapshot", &text(&left["id"])])
            .await["commit_id"],
    );
    let right_commit = text(
        &script
            .json(&root, &["ws", "snapshot", &text(&right["id"])])
            .await["commit_id"],
    );
    script
        .run(&root, &["ws", "release", &text(&right["id"])])
        .await;
    let jj_root = root.clone();
    let rebased = tokio::task::spawn_blocking(move || {
        common::conflict::rebase(&jj_root, &right_commit, &left_commit)
    })
    .await
    .unwrap();
    script.both(&root, &["conflict", "list"]).await;
    script
        .both(&root, &["conflict", "show", "-r", &rebased, "--hunks"])
        .await;
    // R3.27: its assignment, queued, claimed, released and taken over.
    let left_id = text(&left["id"]);
    script.both(&root, &["conflict", "assignments"]).await;
    script
        .both(&root, &["conflict", "assignment", &rebased])
        .await;
    script
        .json(&root, &["conflict", "assign", &rebased, "--queue"])
        .await;
    script
        .run(&root, &["conflict", "assign", &rebased, "--priority", "5"])
        .await;
    script.both(&root, &["conflict", "queue"]).await;
    script
        .json(
            &root,
            &["conflict", "claim", "--next", "--workspace", &left_id],
        )
        .await;
    script
        .json(&root, &["conflict", "release", "--workspace", &left_id])
        .await;
    script
        .run(
            &root,
            &["conflict", "claim", &rebased, "--workspace", &left_id],
        )
        .await;
    script
        .run(&root, &["conflict", "release", "--workspace", &left_id])
        .await;
    script
        .json(&root, &["conflict", "allow", &rebased, "--attempts", "2"])
        .await;
    script.run(&root, &["conflict", "allow", &rebased]).await;
    script.json(&root, &["conflict", "take", &rebased]).await;
    script.run(&root, &["conflict", "take", &rebased]).await;
    script
        .run(&root, &["ws", "release", &text(&left["id"])])
        .await;

    // Releases and GC last: they end the workspaces.
    script.json(&root, &["ws", "release", &a_id]).await;
    script.run(&root, &["ws", "release", &text(&b["id"])]).await;
    script.both(&root, &["ws", "gc", "--dry-run"]).await;

    // Every command ran or says why not.
    let document = common::schema::document();
    for entry in document["cli"]["commands"].as_array().unwrap() {
        let words: Vec<String> = serde_json::from_value(entry["command"].clone()).unwrap();
        let listed = NOT_RUN
            .iter()
            .any(|(command, _)| command.iter().eq(words.iter()));
        assert!(
            script.ran.contains(&words) != listed,
            "{words:?}: {}",
            if listed {
                "ran, and is listed as not run"
            } else {
                "neither run nor listed in NOT_RUN"
            }
        );
    }
}
