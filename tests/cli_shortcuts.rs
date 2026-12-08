//! The root command's shortcuts: `-l`/`--list` for the conversation list and
//! `-S` for `--session`. They are dispatch-level spellings, so what they say
//! has to match the command or option they stand in for — a shortcut that
//! drifts is worse than none.

use std::process::Command;

/// One `yak` run against a store that no other test touches.
fn run(args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_yak"))
        .args(args)
        .env("YAK_USER_PATH", env!("CARGO_TARGET_TMPDIR"))
        .output()
        .expect("run yak");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn the_list_shortcut_prints_what_the_threads_command_prints() {
    let (shortcut, shortcut_err, shortcut_code) = run(&["-l", "--json", "-a"]);
    let (command, command_err, command_code) = run(&["threads", "--json", "-a"]);
    assert_eq!(shortcut_code, 0, "{shortcut_err}");
    assert_eq!(command_code, 0, "{command_err}");
    assert_eq!(shortcut, command);
}

#[test]
fn the_session_shortcut_is_a_value_option_and_the_system_prompt_short_is_not_it() {
    // `-S <id>` is `--session <id>`: bare, it asks for the id it takes
    let (_, err, code) = run(&["-S"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("'-S' requires a value"), "{err}");
    // `-s` still means --system-prompt, so it answers for itself
    let (_, err, code) = run(&["-s"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("'-s' requires a value"), "{err}");
    // the long alias answers under its own name, i.e. it was not folded away
    let (_, err, code) = run(&["--sess"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("'--sess' requires a value"), "{err}");
}
