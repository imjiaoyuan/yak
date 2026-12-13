//! CLI aliases share listing and session restoration behavior.

#[allow(dead_code)]
#[path = "../src/core/db.rs"]
mod db;
#[allow(dead_code)]
#[path = "../src/core/sync.rs"]
mod sync;
#[allow(dead_code)]
#[path = "../src/core/testutil.rs"]
mod testutil;
mod core {
    pub(crate) use super::{db, sync};
}

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn scratch_home(tag: &str) -> PathBuf {
    let home = testutil::scratch_dir(tag).canonicalize().unwrap();
    // Windows canonicalize adds a verbatim prefix that current_dir omits.
    #[cfg(windows)]
    {
        let path = home.to_str().expect("scratch directory is Unicode");
        if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(local) = path.strip_prefix(r"\\?\") {
            return PathBuf::from(local);
        }
    }
    home
}

fn run(home: &Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_yak"))
        .args(args)
        .env("YAK_USER_PATH", home)
        .env_remove("YAK_MODEL")
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .expect("run yak");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn seed(home: &Path, id: &str, cwd: &Path, ts: &str) {
    let threads = home.join("threads");
    std::fs::create_dir_all(&threads).unwrap();
    let turn = serde_json::json!({
        "id": "t1", "ts": ts, "mode": "agent", "model": "shortcut-test/missing",
        "cwd": cwd, "prompt": "fixture", "response": "ok", "messages": []
    });
    std::fs::write(threads.join(format!("{id}.jsonl")), format!("{turn}\n")).unwrap();
}

#[test]
fn list_aliases_forward_scope_and_limit_flags() {
    let home = scratch_home("cli-list-aliases");
    seed(
        &home,
        "01m99k00000000000000000000",
        &home,
        "2026-10-20T10:00:00+00:00",
    );
    seed(
        &home,
        "01m99k00000000000000000001",
        &home.join("other"),
        "2026-10-20T11:00:00+00:00",
    );
    for flags in [
        vec!["--json"],
        vec!["--json", "-a"],
        vec!["--json", "-a", "-n", "1"],
    ] {
        let mut args = vec!["threads"];
        args.extend(&flags);
        let expected = run(&home, &args);
        assert_eq!(expected.2, 0, "{}", expected.1);
        let rows: serde_json::Value = serde_json::from_str(&expected.0).unwrap();
        assert_eq!(
            rows.as_array().unwrap().len(),
            if flags.len() == 2 { 2 } else { 1 }
        );
        for alias in ["-l", "--list"] {
            args[0] = alias;
            assert_eq!(run(&home, &args), expected);
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn session_aliases_restore_the_stored_model_in_agent_and_rpc() {
    let home = scratch_home("cli-session-aliases");
    let id = "01m99k00000000000000000000";
    seed(&home, id, &home, "2026-10-20T10:00:00+00:00");
    for rpc in [false, true] {
        let args = if rpc {
            vec!["--rpc", "--session", id]
        } else {
            vec!["--session", id, "task"]
        };
        let expected = run(&home, &args);
        assert_eq!(expected.2, 1, "{}", expected.1);
        assert!(
            expected.1.contains("shortcut-test/missing"),
            "{}",
            expected.1
        );
        for alias in ["-S", "--sess", "--cid"] {
            let mut args = args.clone();
            args[usize::from(rpc)] = alias;
            assert_eq!(run(&home, &args), expected);
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn session_and_system_prompt_shorts_require_their_own_values() {
    let home = scratch_home("cli-short-values");
    for option in ["-S", "-s", "--sess"] {
        let (_, err, code) = run(&home, &[option]);
        assert_eq!(code, 2, "{err}");
        assert!(
            err.contains(&format!("'{option}' requires a value")),
            "{err}"
        );
    }
    std::fs::remove_dir_all(home).unwrap();
}
