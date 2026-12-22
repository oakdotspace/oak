//! `oak completions` — print a shell-completion script, or install one.
//!
//! `oak completions <SHELL>` prints the script to stdout. `--install` writes
//! it to the shell's usual per-user location instead (creating directories as
//! needed) and prints the startup-file lines the shell still needs to load
//! it. It never edits startup files itself.

use std::fs;
use std::path::{Path, PathBuf};

use clap_complete::Shell;
use oak_core::{OakError, Result};

use crate::output;

/// What `--install` does for one shell, worked out from the environment.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// Where the script goes.
    path: PathBuf,
    /// The startup file the missing lines belong in, if any are missing.
    rc_file: Option<PathBuf>,
    /// Lines to add to `rc_file` so the shell loads the script.
    missing_lines: Vec<String>,
}

/// The environment `--install` looks at, gathered once so it can be faked in
/// tests.
struct Env {
    home: PathBuf,
    var: Lookup<str>,
    read: Lookup<Path>,
}

/// An environment variable or file read: `None` when it isn't there.
type Lookup<K> = Box<dyn Fn(&K) -> Option<String>>;

impl Env {
    fn real() -> Result<Env> {
        let home = dirs::home_dir().ok_or_else(|| {
            OakError::InvalidArgument("could not determine your home directory".to_string())
        })?;
        Ok(Env {
            home,
            var: Box::new(|name| std::env::var(name).ok().filter(|v| !v.is_empty())),
            read: Box::new(|path| fs::read_to_string(path).ok()),
        })
    }

    /// `$name` as a directory, or `home/fallback` when it is unset.
    fn dir(&self, name: &str, fallback: &str) -> PathBuf {
        (self.var)(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.join(fallback))
    }
}

/// The shell named by `$SHELL`, if it is one `--install` supports.
fn detect(env: &Env) -> Option<Shell> {
    let login = (env.var)("SHELL")?;
    match Path::new(&login).file_name()?.to_str()? {
        "zsh" => Some(Shell::Zsh),
        "bash" => Some(Shell::Bash),
        "fish" => Some(Shell::Fish),
        _ => None,
    }
}

fn plan(shell: Shell, env: &Env) -> Result<Plan> {
    match shell {
        Shell::Zsh => {
            let dir = env.home.join(".zfunc");
            let rc = env.dir("ZDOTDIR", "").join(".zshrc");
            let rc_text = (env.read)(&rc).unwrap_or_default();
            let on_fpath = rc_text.contains(".zfunc")
                || (env.var)("FPATH")
                    .is_some_and(|fpath| fpath.split(':').any(|d| Path::new(d) == dir));
            // oh-my-zsh and prezto run compinit themselves.
            let has_compinit = ["compinit", "oh-my-zsh.sh", "zprezto"]
                .iter()
                .any(|needle| rc_text.contains(needle));
            let mut missing = Vec::new();
            if !on_fpath {
                missing.push("fpath=(~/.zfunc $fpath)".to_string());
            }
            if !has_compinit {
                missing.push("autoload -Uz compinit && compinit".to_string());
            }
            Ok(Plan {
                path: dir.join("_oak"),
                rc_file: (!missing.is_empty()).then_some(rc),
                missing_lines: missing,
            })
        }
        Shell::Bash => {
            // bash-completion 2 loads this directory on demand.
            let path = env
                .dir("XDG_DATA_HOME", ".local/share")
                .join("bash-completion/completions/oak");
            let startup = [
                env.home.join(".bashrc"),
                env.home.join(".bash_profile"),
                env.home.join(".profile"),
                PathBuf::from("/etc/bash.bashrc"),
                PathBuf::from("/etc/bashrc"),
                PathBuf::from("/etc/profile"),
            ];
            let loads_bash_completion = startup.iter().any(|file| {
                (env.read)(file).is_some_and(|text| {
                    text.contains("bash_completion") || text.contains("bash-completion")
                })
            });
            let rc = env.home.join(".bashrc");
            Ok(if loads_bash_completion {
                Plan {
                    path,
                    rc_file: None,
                    missing_lines: Vec::new(),
                }
            } else {
                let line = format!("source {}", tilde(&path, &env.home));
                Plan {
                    path,
                    rc_file: Some(rc),
                    missing_lines: vec![line],
                }
            })
        }
        Shell::Fish => Ok(Plan {
            // fish autoloads this directory.
            path: env
                .dir("XDG_CONFIG_HOME", ".config")
                .join("fish/completions/oak.fish"),
            rc_file: None,
            missing_lines: Vec::new(),
        }),
        other => Err(OakError::Usage(format!(
            "--install supports bash, zsh and fish. For {other}, print the script \
             with `oak completions {other}` and save it where {other} loads completions"
        ))),
    }
}

/// `path` with the home directory written as `~`.
fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        // A shell reads this line, so with `/` on Windows too.
        Ok(rest) => format!("~/{}", crate::pathutil::tree_path_lossy(rest)),
        Err(_) => path.display().to_string(),
    }
}

/// `oak completions --install [SHELL]`.
pub fn install(shell: Option<Shell>, script: impl Fn(Shell) -> String) -> Result<()> {
    let env = Env::real()?;
    let shell = match shell.or_else(|| detect(&env)) {
        Some(shell) => shell,
        None => {
            return Err(OakError::Usage(
                "could not tell your shell from $SHELL. Name it: \
                 oak completions --install zsh (or bash, fish)"
                    .to_string(),
            ));
        }
    };
    let plan = plan(shell, &env)?;
    if let Some(parent) = plan.path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&plan.path, script(shell))?;

    output::success(&format!(
        "Wrote {shell} completions to {}",
        tilde(&plan.path, &env.home)
    ));
    match &plan.rc_file {
        Some(rc) if !plan.missing_lines.is_empty() => {
            output::print_line(&format!("Add to {}:", tilde(rc, &env.home)));
            for line in &plan.missing_lines {
                output::print_line(&format!("  {line}"));
            }
            output::print_line("Then open a new shell.");
        }
        _ => output::print_line("Open a new shell to use them."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(home: &str, vars: &[(&str, &str)], files: &[(&str, &str)]) -> Env {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let files: HashMap<PathBuf, String> = files
            .iter()
            .map(|(k, v)| (PathBuf::from(k), v.to_string()))
            .collect();
        Env {
            home: PathBuf::from(home),
            var: Box::new(move |name| vars.get(name).cloned()),
            read: Box::new(move |path| files.get(path).cloned()),
        }
    }

    #[test]
    fn detects_shell_from_login_shell_path() {
        assert_eq!(
            detect(&env("/h", &[("SHELL", "/bin/zsh")], &[])),
            Some(Shell::Zsh)
        );
        assert_eq!(
            detect(&env("/h", &[("SHELL", "/opt/homebrew/bin/fish")], &[])),
            Some(Shell::Fish)
        );
        assert_eq!(detect(&env("/h", &[("SHELL", "/bin/tcsh")], &[])), None);
        assert_eq!(detect(&env("/h", &[], &[])), None);
    }

    #[test]
    fn zsh_with_empty_rc_needs_fpath_and_compinit() {
        let plan = plan(Shell::Zsh, &env("/h", &[], &[])).unwrap();
        assert_eq!(plan.path, PathBuf::from("/h/.zfunc/_oak"));
        assert_eq!(plan.rc_file, Some(PathBuf::from("/h/.zshrc")));
        assert_eq!(
            plan.missing_lines,
            vec![
                "fpath=(~/.zfunc $fpath)",
                "autoload -Uz compinit && compinit"
            ]
        );
    }

    #[test]
    fn zsh_with_both_lines_needs_nothing() {
        let rc = "fpath=(~/.zfunc $fpath)\nautoload -Uz compinit && compinit\n";
        let plan = plan(Shell::Zsh, &env("/h", &[], &[("/h/.zshrc", rc)])).unwrap();
        assert!(plan.missing_lines.is_empty());
        assert_eq!(plan.rc_file, None);
    }

    #[test]
    fn zsh_oh_my_zsh_counts_as_compinit_and_zdotdir_is_honoured() {
        let plan = plan(
            Shell::Zsh,
            &env(
                "/h",
                &[("ZDOTDIR", "/h/.config/zsh")],
                &[("/h/.config/zsh/.zshrc", "source $ZSH/oh-my-zsh.sh\n")],
            ),
        )
        .unwrap();
        assert_eq!(plan.missing_lines, vec!["fpath=(~/.zfunc $fpath)"]);
        assert_eq!(plan.rc_file, Some(PathBuf::from("/h/.config/zsh/.zshrc")));
    }

    #[test]
    fn zsh_fpath_from_environment_counts() {
        let plan = plan(
            Shell::Zsh,
            &env(
                "/h",
                &[("FPATH", "/usr/share/zsh/functions:/h/.zfunc")],
                &[("/h/.zshrc", "compinit\n")],
            ),
        )
        .unwrap();
        assert!(plan.missing_lines.is_empty());
    }

    #[test]
    fn bash_without_bash_completion_gets_a_source_line() {
        let plan = plan(Shell::Bash, &env("/h", &[], &[])).unwrap();
        assert_eq!(
            plan.path,
            PathBuf::from("/h/.local/share/bash-completion/completions/oak")
        );
        assert_eq!(
            plan.missing_lines,
            vec!["source ~/.local/share/bash-completion/completions/oak"]
        );
        assert_eq!(plan.rc_file, Some(PathBuf::from("/h/.bashrc")));
    }

    #[test]
    fn bash_with_bash_completion_needs_nothing() {
        let profile = "[[ -r \"/opt/homebrew/etc/profile.d/bash_completion.sh\" ]] && . \"/opt/homebrew/etc/profile.d/bash_completion.sh\"\n";
        let plan = plan(
            Shell::Bash,
            &env(
                "/h",
                &[("XDG_DATA_HOME", "/data")],
                &[("/h/.bash_profile", profile)],
            ),
        )
        .unwrap();
        assert_eq!(
            plan.path,
            PathBuf::from("/data/bash-completion/completions/oak")
        );
        assert!(plan.missing_lines.is_empty());
    }

    #[test]
    fn fish_autoloads() {
        let plan = plan(Shell::Fish, &env("/h", &[], &[])).unwrap();
        assert_eq!(
            plan.path,
            PathBuf::from("/h/.config/fish/completions/oak.fish")
        );
        assert!(plan.missing_lines.is_empty());
    }

    #[test]
    fn other_shells_are_refused() {
        assert!(matches!(
            plan(Shell::Elvish, &env("/h", &[], &[])),
            Err(OakError::Usage(_))
        ));
    }
}
