// Command line parsing. Kept separate from main so it can be tested.

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    // Run poll-mode jobs forever.
    Watch,
    // Cycle poll-mode jobs once, run what is new, exit. For timers and cron.
    Once,
    // Validate the config and exit without touching anything.
    Check,
    // Run all jobs forever and accept webhooks for webhook-mode jobs here.
    Serve(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cli {
    pub config: PathBuf,
    pub mode: Mode,
    pub foreground: bool,
}

pub const DEFAULT_ADDR: &str = "127.0.0.1:8931";

pub const USAGE: &str = "\
hooksd watches remote git branches and runs commands when one moves.

usage: hooksd --config <file> [--check | --once | watch | serve [addr]]

  --config <file>   job definitions (required)
  --check           validate the config, then exit
  --once            cycle poll-mode jobs once, run what changed, then exit
  watch             poll poll-mode jobs forever (default)
  serve [addr]      run all jobs and accept webhooks for webhook jobs, default 127.0.0.1:8931
  --foreground      keep logs on stderr instead of the state directory
  -h, --help        show this text
  -V, --version     show the version
";

#[derive(Debug, PartialEq)]
pub enum Invocation {
    Run(Cli),
    Help,
    Version,
}

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Invocation, String> {
    let mut config: Option<PathBuf> = None;
    let mut mode: Option<Mode> = None;
    let mut foreground = false;

    let mut it = args.into_iter().peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "-V" | "--version" => return Ok(Invocation::Version),
            "--foreground" => foreground = true,
            "--config" | "-c" => {
                let value = it.next().ok_or_else(|| "--config needs a path".to_string())?;
                config = Some(PathBuf::from(value));
            }
            "--check" => set_mode(&mut mode, Mode::Check)?,
            "--once" => set_mode(&mut mode, Mode::Once)?,
            "watch" => set_mode(&mut mode, Mode::Watch)?,
            "serve" => {
                // A following argument that is not a flag is the address.
                let addr = match it.peek() {
                    Some(next) if !next.starts_with('-') => it.next().expect("peeked"),
                    _ => DEFAULT_ADDR.to_string(),
                };
                addr.parse::<std::net::SocketAddr>()
                    .map_err(|e| format!("serve address {:?} is not valid: {}", addr, e))?;
                set_mode(&mut mode, Mode::Serve(addr))?;
            }
            other => return Err(format!("unknown argument {:?}", other)),
        }
    }

    let config = config.ok_or_else(|| "no --config given".to_string())?;
    Ok(Invocation::Run(Cli { config, mode: mode.unwrap_or(Mode::Watch), foreground }))
}

fn set_mode(slot: &mut Option<Mode>, mode: Mode) -> Result<(), String> {
    match slot {
        Some(existing) => Err(format!("{:?} and {:?} cannot be combined", existing, mode)),
        None => {
            *slot = Some(mode);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Invocation, String> {
        parse(args.iter().map(|s| s.to_string()))
    }

    fn cli(args: &[&str]) -> Cli {
        match run(args).expect("should parse") {
            Invocation::Run(cli) => cli,
            other => panic!("expected a run, got {:?}", other),
        }
    }

    #[test]
    fn defaults_to_watch() {
        let c = cli(&["--config", "jobs.json"]);
        assert_eq!(c.mode, Mode::Watch);
        assert_eq!(c.config, PathBuf::from("jobs.json"));
        assert!(!c.foreground);
    }

    #[test]
    fn accepts_the_short_config_flag() {
        assert_eq!(cli(&["-c", "/etc/hooks.json"]).config, PathBuf::from("/etc/hooks.json"));
    }

    #[test]
    fn parses_each_mode() {
        assert_eq!(cli(&["--config", "j", "--check"]).mode, Mode::Check);
        assert_eq!(cli(&["--config", "j", "--once"]).mode, Mode::Once);
        assert_eq!(cli(&["--config", "j", "watch"]).mode, Mode::Watch);
        assert_eq!(
            cli(&["--config", "j", "serve"]).mode,
            Mode::Serve(DEFAULT_ADDR.to_string())
        );
        assert_eq!(
            cli(&["--config", "j", "serve", "0.0.0.0:9000"]).mode,
            Mode::Serve("0.0.0.0:9000".to_string())
        );
    }

    #[test]
    fn rejects_conflicting_modes() {
        let err = run(&["--config", "j", "--once", "--check"]).unwrap_err();
        assert!(err.contains("cannot be combined"), "{}", err);
    }

    #[test]
    fn rejects_bad_serve_address() {
        let err = run(&["--config", "j", "serve", "nonsense"]).unwrap_err();
        assert!(err.contains("not valid"), "{}", err);
    }

    #[test]
    fn requires_a_config() {
        assert!(run(&["--once"]).unwrap_err().contains("no --config"));
    }

    #[test]
    fn reports_unknown_arguments() {
        assert!(run(&["--config", "j", "--nope"]).unwrap_err().contains("unknown argument"));
    }

    #[test]
    fn handles_help_and_version() {
        assert_eq!(run(&["--help"]), Ok(Invocation::Help));
        assert_eq!(run(&["-V"]), Ok(Invocation::Version));
    }
}
