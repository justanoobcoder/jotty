//! Command-line arguments.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// The text `--help` prints.
pub const USAGE: &str = "\
Usage: jotty [OPTIONS] [-e COMMAND [ARGS...]]
       jotty [-c PATH] config [export [--merged] [--nix]]
       jotty config reset

Options:
  -c, --config PATH    Use this config file instead of the default
                       ($XDG_CONFIG_HOME/jotty/config.toml); the
                       overrides still apply over it
  -a, --app-id ID      Use this application ID for the window instead of
                       window.app_id
  -T, --title TITLE    Give the window this title, which programs can't
                       change
  -D, --working-directory DIR
                       Start in DIR instead of the current directory
  -e, --command CMD..  Run CMD with its arguments instead of the shell
      --single-instance
                       Open the window in the jotty already running for
                       this Wayland display and config file, if there is
                       one, and exit
  -h, --help           Print this help
  -V, --version        Print the version

Config commands (overrides in $XDG_STATE_HOME/jotty/overrides.toml):
  config               Edit the overrides in a TUI
  config export        Print the overrides as TOML
         --merged      Print the config file merged with the overrides
         --nix         Print a Nix attrset for programs.jotty.settings
  config reset         Remove all overrides
";

/// Options for running a window.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub config: Option<PathBuf>,
    /// The window's application ID instead of the config's.
    pub app_id: Option<String>,
    /// The window's title, whatever the program sets.
    pub title: Option<String>,
    /// The directory to start in instead of the current one.
    pub working_directory: Option<PathBuf>,
    /// Program and arguments to run instead of the shell.
    pub command: Option<Vec<OsString>>,
    /// Hand the window over to the jotty already running.
    pub single_instance: bool,
}

/// What the command line asks jotty to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    Run(Options),
    /// `jotty config ...`, with the `--config` file given before it.
    Config(Option<PathBuf>, ConfigCommand),
    Help,
    Version,
}

/// A `jotty config` subcommand.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigCommand {
    /// Edit the overrides in the TUI.
    Edit,
    /// Print the overrides, or with `merged` the config file merged with
    /// them, as TOML or as Nix.
    Export { merged: bool, nix: bool },
    /// Remove the overrides.
    Reset,
}

fn parse_config_command(args: impl Iterator<Item = OsString>) -> Result<ConfigCommand, String> {
    let args: Vec<OsString> = args.collect();
    let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
    match args.split_first() {
        Some((&b"export", flags)) => {
            let (mut merged, mut nix) = (false, false);
            for flag in flags {
                match *flag {
                    b"--merged" => merged = true,
                    b"--nix" => nix = true,
                    _ => {
                        let flag = String::from_utf8_lossy(flag);
                        return Err(format!("unknown argument {flag:?} for config export"));
                    }
                }
            }
            Ok(ConfigCommand::Export { merged, nix })
        }
        Some((&b"reset", [])) => Ok(ConfigCommand::Reset),
        Some((&b"reset", _)) => Err("config reset takes no arguments".into()),
        Some((other, _)) => Err(format!(
            "unknown config command {:?}",
            String::from_utf8_lossy(other)
        )),
        None => Ok(ConfigCommand::Edit),
    }
}

/// An argument's name, and the value that a long option may carry after a
/// `=`.
fn split_value(arg: &OsStr) -> (&OsStr, Option<&OsStr>) {
    let bytes = arg.as_bytes();
    match bytes.iter().position(|&b| b == b'=') {
        Some(i) if bytes.starts_with(b"--") => (
            OsStr::from_bytes(&bytes[..i]),
            Some(OsStr::from_bytes(&bytes[i + 1..])),
        ),
        _ => (arg, None),
    }
}

/// The value of an option that takes text; `None` if it is empty, which
/// means the default.
fn text(option: &str, value: OsString) -> Result<Option<String>, String> {
    let value = value
        .into_string()
        .map_err(|value| format!("the value of {option} isn't UTF-8: {value:?}"))?;
    Ok(Some(value).filter(|v| !v.is_empty()))
}

/// Parses the arguments, which needn't be UTF-8: paths and commands are
/// passed on as they are.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (name, inline) = split_value(&arg);
        // The options that take a value, after a `=` or as the next argument.
        let mut value = |missing: &str| match inline {
            Some(value) => Ok(value.to_os_string()),
            None => args.next().ok_or(missing.to_owned()),
        };
        match name.as_bytes() {
            b"-c" | b"--config" => {
                options.config = Some(value("--config needs a path")?.into());
                continue;
            }
            b"-a" | b"--app-id" => {
                options.app_id = text("--app-id", value("--app-id needs an ID")?)?;
                continue;
            }
            b"-T" | b"--title" => {
                options.title = text("--title", value("--title needs a title")?)?;
                continue;
            }
            b"-D" | b"--working-directory" => {
                let dir = value("--working-directory needs a directory")?;
                options.working_directory = Some(dir.into());
                continue;
            }
            _ => {}
        }
        match arg.as_bytes() {
            b"-h" | b"--help" => return Ok(Parsed::Help),
            b"-V" | b"--version" => return Ok(Parsed::Version),
            b"--single-instance" => options.single_instance = true,
            b"config" => {
                let command = parse_config_command(args)?;
                return Ok(Parsed::Config(options.config, command));
            }
            b"-e" | b"--command" => {
                let command: Vec<OsString> = args.by_ref().collect();
                if command.is_empty() {
                    return Err("--command needs a program".into());
                }
                options.command = Some(command);
            }
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    Ok(Parsed::Run(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Parsed, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn arguments_need_not_be_utf8() {
        let name = OsStr::from_bytes(b"caf\xe9.txt").to_os_string();
        let args = ["-e".into(), "vim".into(), name.clone()];
        let Ok(Parsed::Run(options)) = parse(args) else {
            panic!()
        };
        assert_eq!(options.command.unwrap(), ["vim".into(), name]);
    }

    #[test]
    fn no_arguments() {
        assert_eq!(run(&[]), Ok(Parsed::Run(Options::default())));
    }

    #[test]
    fn help_and_version() {
        assert_eq!(run(&["--help"]), Ok(Parsed::Help));
        assert_eq!(run(&["-V"]), Ok(Parsed::Version));
    }

    #[test]
    fn config_path() {
        let expected = Parsed::Run(Options {
            config: Some("/tmp/x.toml".into()),
            ..Options::default()
        });
        assert_eq!(run(&["-c", "/tmp/x.toml"]), Ok(expected));
        assert!(
            matches!(run(&["--config=/a"]), Ok(Parsed::Run(o)) if o.config == Some("/a".into()))
        );
        assert!(run(&["--config"]).is_err());
    }

    #[test]
    fn app_id_and_title() {
        for args in [
            &["-a", "float", "-T", "A title"][..],
            &["--app-id", "float", "--title", "A title"],
            &["--app-id=float", "--title=A title"],
        ] {
            let Ok(Parsed::Run(options)) = run(args) else {
                panic!("{args:?}")
            };
            assert_eq!(options.app_id.as_deref(), Some("float"));
            assert_eq!(options.title.as_deref(), Some("A title"));
        }
        // Empty ones mean the config's.
        assert_eq!(
            run(&["--app-id=", "-T", ""]),
            Ok(Parsed::Run(Options::default()))
        );
        assert!(run(&["--app-id"]).is_err());
        assert!(run(&["--title"]).is_err());
        let latin1 = OsStr::from_bytes(b"caf\xe9").to_os_string();
        assert!(parse(["--title".into(), latin1]).is_err());
    }

    #[test]
    fn working_directory() {
        for args in [
            &["-D", "/tmp"][..],
            &["--working-directory", "/tmp"],
            &["--working-directory=/tmp"],
        ] {
            let Ok(Parsed::Run(options)) = run(args) else {
                panic!("{args:?}")
            };
            assert_eq!(options.working_directory, Some("/tmp".into()));
        }
        assert!(run(&["-D"]).is_err());
        // After -e, it is the program's.
        let Ok(Parsed::Run(options)) = run(&["-e", "foot", "-D", "/tmp"]) else {
            panic!()
        };
        assert_eq!(options.working_directory, None);
        assert_eq!(options.command.unwrap(), ["foot", "-D", "/tmp"]);
    }

    #[test]
    fn only_long_options_that_take_a_value_take_one_after_an_equals_sign() {
        for arg in ["-D=/tmp", "--help=x", "--single-instance=x", "--bogus=x"] {
            assert!(run(&[arg]).is_err(), "{arg}");
        }
        // The value may hold a `=`.
        let Ok(Parsed::Run(options)) = run(&["--config=/a=b"]) else {
            panic!()
        };
        assert_eq!(options.config, Some("/a=b".into()));
    }

    #[test]
    fn command_takes_the_rest() {
        let parsed = run(&["-c", "c.toml", "-e", "vim", "-c", "q"]).unwrap();
        let Parsed::Run(options) = parsed else {
            panic!()
        };
        assert_eq!(options.command.unwrap(), ["vim", "-c", "q"]);
        assert_eq!(options.config, Some("c.toml".into()));
        assert!(run(&["-e"]).is_err());
    }

    #[test]
    fn single_instance() {
        let Ok(Parsed::Run(options)) = run(&["--single-instance", "-e", "htop"]) else {
            panic!()
        };
        assert!(options.single_instance);
        assert_eq!(options.command.unwrap(), ["htop"]);
        // After -e, it is the program's.
        let Ok(Parsed::Run(options)) = run(&["-e", "vim", "--single-instance"]) else {
            panic!()
        };
        assert!(!options.single_instance);
    }

    #[test]
    fn unknown_argument() {
        assert!(run(&["--bogus"]).is_err());
    }

    #[test]
    fn config_commands() {
        let export = |merged, nix| Ok(Parsed::Config(None, ConfigCommand::Export { merged, nix }));
        assert_eq!(
            run(&["config", "export"]),
            export(/* merged= */ false, /* nix= */ false)
        );
        assert_eq!(
            run(&["config", "export", "--nix", "--merged"]),
            export(/* merged= */ true, /* nix= */ true)
        );
        assert_eq!(
            run(&["-c", "/a.toml", "config", "reset"]),
            Ok(Parsed::Config(Some("/a.toml".into()), ConfigCommand::Reset))
        );
        assert_eq!(
            run(&["config"]),
            Ok(Parsed::Config(None, ConfigCommand::Edit))
        );
        assert!(run(&["config", "reset", "now"]).is_err());
        assert!(run(&["config", "export", "--json"]).is_err());
        assert!(run(&["config", "frobnicate"]).is_err());
        // After -e, `config` is the program's.
        let Ok(Parsed::Run(options)) = run(&["-e", "config"]) else {
            panic!()
        };
        assert_eq!(options.command.unwrap(), ["config"]);
    }
}
