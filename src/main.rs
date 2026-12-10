//! yak — a plugin-based harness for LLMs in Rust.

mod agent;
mod b64;
mod commands;
mod core;
mod jsonfmt;
mod platform;
mod providers;
mod read;
mod term;
mod theme;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const ABOUT: &str = "\
A plugin-based harness for LLMs in Rust

Usage:
  yak [flags] [PROMPT]

Bare `yak` opens an interactive session; `yak \"task\"` runs one
agentic task with tools.

Available commands:
  export      Export a conversation as markdown (also: /export)
  threads     List recent conversations (--all, --json, -n N)
  -l, --list  That same list without the subcommand

Notable flags:
  --rpc          Long-lived JSONL control mode (commands in, events out)
  --json         One task as a JSON event stream
  -r, --resume   Browse past sessions and continue one
  -S, --session  Continue the session with the given ID

Flags:
  -h, --help      Show this message and exit
  -v, --version   Show the version number
";

fn main() {
    crate::platform::init_console();
    // SIGPIPE stays ignored (the std default): a broken pipe or socket — a
    // dead extension child, a provider that hung up, `yak logs | head` —
    // surfaces as a write error instead of killing the process silently.
    // The one user-visible case, output into a closed shell pipe, panics
    // inside print!/eprint!; the hook below exits quietly on it, which is
    // what a SIGPIPE death used to do.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let code = dispatch(&argv);
    crate::platform::restore_console();
    std::process::exit(code);
}

fn dispatch(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("--version" | "-v") => {
            println!("yak, version {VERSION}");
            0
        }
        Some("--help" | "-h" | "help") => {
            print!("{ABOUT}");
            0
        }
        Some("export") => commands::export::run(argv),
        Some("threads") => commands::threads::run(argv),
        // `-l`/`--list` is `threads`: the one list, reachable without a
        // subcommand. Its own flags still parse, so `-l --json` and `-l -a`
        // read as the `threads` command they are
        Some("-l" | "--list") => {
            let mut rest = vec!["threads".to_string()];
            rest.extend(argv.iter().skip(1).cloned());
            commands::threads::run(&rest)
        }
        // the long-lived control mode: routes before the agent's own flag
        // table so its stdin belongs to the protocol, never to a piped
        // prompt
        _ if argv.iter().any(|a| a == "--rpc") => commands::rpc::run(argv),
        // everything else (a flag, a plain word or text) is the agent: bare
        // `yak` on a terminal is the interactive REPL, text and pipes are
        // one-shot tasks
        _ => commands::agent::run(argv),
    }
}
