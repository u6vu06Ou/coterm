use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use tempfile::{Builder, TempDir};

use crate::PtyError;
use crate::shell::ShellKind;

/// A private, per-process startup directory. It stays alive until the PTY reader
/// finishes, and is removed on every spawn failure, natural exit, kill, or drop.
pub(crate) struct ShellIntegration {
    directory: TempDir,
    variable: &'static str,
}

impl ShellIntegration {
    pub(crate) fn prepare(
        kind: ShellKind,
        environment: &BTreeMap<String, String>,
    ) -> Result<Option<Self>, PtyError> {
        // Library unit tests that inject synthetic OSC/state output can opt out;
        // integration tests compile the library without cfg(test) and cannot.
        #[cfg(test)]
        if environment.contains_key("COTERM_TEST_DISABLE_SHELL_INTEGRATION") {
            return Ok(None);
        }
        let variable = match kind {
            ShellKind::Bash => "HOME",
            ShellKind::Zsh => "ZDOTDIR",
            _ => return Ok(None),
        };
        let directory = Builder::new()
            .prefix("coterm-u2-shell-")
            .tempdir()
            .map_err(|error| integration_error("create temporary startup directory", error))?;
        let directory_path = directory.path().to_str().ok_or_else(|| {
            PtyError::SpawnFailed(
                "Failed to prepare shell integration: temporary path is not UTF-8.".to_owned(),
            )
        })?;
        let original_home = environment.get("HOME");
        let source_home = original_home
            .cloned()
            .or_else(login_home)
            .unwrap_or_default();
        let files = match kind {
            ShellKind::Bash => vec![(
                ".bash_profile",
                bash_startup(original_home.map(String::as_str), &source_home),
            )],
            ShellKind::Zsh => zsh_startup(
                environment.get("ZDOTDIR").map(String::as_str),
                &source_home,
                directory_path,
            )
            .into_iter()
            .collect(),
            _ => unreachable!("unsupported kinds returned above"),
        };
        for (name, contents) in files {
            write_startup_file(directory.path(), name, &contents)?;
        }
        Ok(Some(Self {
            directory,
            variable,
        }))
    }

    pub(crate) fn apply(&self, environment: &mut BTreeMap<String, String>) {
        environment.insert(
            self.variable.to_owned(),
            self.directory.path().to_string_lossy().into_owned(),
        );
    }
}

#[cfg(test)]
impl ShellIntegration {
    fn directory_path(&self) -> &Path {
        self.directory.path()
    }
}

fn integration_error(action: &str, error: std::io::Error) -> PtyError {
    PtyError::SpawnFailed(format!(
        "Failed to prepare native shell integration while attempting to {action}: {error}"
    ))
}

fn write_startup_file(directory: &Path, name: &str, contents: &str) -> Result<(), PtyError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(name))
        .map_err(|error| integration_error("create a temporary startup file", error))?;
    file.write_all(contents.as_bytes())
        .map_err(|error| integration_error("write a temporary startup file", error))
}

fn login_home() -> Option<String> {
    use uzers::os::unix::UserExt;

    let user = uzers::get_user_by_uid(uzers::get_current_uid())?;
    Some(user.home_dir().to_string_lossy().into_owned())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn bash_startup(original_home: Option<&str>, source_home: &str) -> String {
    let restore_home = if original_home.is_some() {
        "HOME=\"$__coterm_u2_source_home\"; export HOME"
    } else {
        "unset HOME"
    };
    format!(
        "# Coterm U2: restore the caller's HOME before running its real login profile.\n\
         __coterm_u2_source_home={source_home}\n\
         {restore_home}\n\
         if [[ -r \"$__coterm_u2_source_home/.bash_profile\" ]]; then\n\
           builtin . \"$__coterm_u2_source_home/.bash_profile\"\n\
         elif [[ -r \"$__coterm_u2_source_home/.bash_login\" ]]; then\n\
           builtin . \"$__coterm_u2_source_home/.bash_login\"\n\
         elif [[ -r \"$__coterm_u2_source_home/.profile\" ]]; then\n\
           builtin . \"$__coterm_u2_source_home/.profile\"\n\
         fi\n\
         unset __coterm_u2_source_home\n\
         {BASH_INTEGRATION}\n",
        source_home = shell_quote(source_home),
    )
}

fn zsh_startup(
    original_zdotdir: Option<&str>,
    source_home: &str,
    temporary_zdotdir: &str,
) -> [(&'static str, String); 4] {
    let initial_zdotdir = original_zdotdir.unwrap_or(source_home);
    let zdotdir_was_set = if original_zdotdir.is_some() { 1 } else { 0 };
    let prelude = format!(
        "# Coterm U2: forward every zsh startup phase to the real ZDOTDIR.\n\
         typeset -g __coterm_u2_user_zdotdir={initial_zdotdir}\n\
         typeset -g __coterm_u2_zdotdir_set={zdotdir_was_set}\n\
         typeset -g __coterm_u2_temp_zdotdir={temporary_zdotdir}\n\
         {ZSH_FORWARD_FUNCTION}\n\
         __coterm_u2_forward_startup .zshenv forward\n",
        initial_zdotdir = shell_quote(initial_zdotdir),
        temporary_zdotdir = shell_quote(temporary_zdotdir),
    );
    [
        (".zshenv", prelude),
        (
            ".zprofile",
            "__coterm_u2_forward_startup .zprofile forward\n".to_owned(),
        ),
        (
            ".zshrc",
            "__coterm_u2_forward_startup .zshrc forward\n".to_owned(),
        ),
        (
            ".zlogin",
            format!(
                "__coterm_u2_forward_startup .zlogin final\n\
                 unset __coterm_u2_user_zdotdir __coterm_u2_zdotdir_set __coterm_u2_temp_zdotdir\n\
                 unfunction __coterm_u2_forward_startup\n\
                 {ZSH_INTEGRATION}\n"
            ),
        ),
    ]
}

const ZSH_FORWARD_FUNCTION: &str = r#"__coterm_u2_forward_startup() {
  local __coterm_u2_file="$1"
  if [[ "${__coterm_u2_zdotdir_set:-0}" == 1 ]]; then
    typeset -gx ZDOTDIR="$__coterm_u2_user_zdotdir"
  else
    unset ZDOTDIR
  fi
  if [[ -r "$__coterm_u2_user_zdotdir/$__coterm_u2_file" ]]; then
    source "$__coterm_u2_user_zdotdir/$__coterm_u2_file"
  fi
  if [[ ${+ZDOTDIR} == 1 ]]; then
    __coterm_u2_user_zdotdir="$ZDOTDIR"
    __coterm_u2_zdotdir_set=1
  else
    __coterm_u2_user_zdotdir="${HOME-}"
    __coterm_u2_zdotdir_set=0
  fi
  if [[ "${2-}" == forward ]]; then
    typeset -gx ZDOTDIR="$__coterm_u2_temp_zdotdir"
  fi
}"#;

const BASH_INTEGRATION: &str = r#"# Coterm U2 OSC 133/633 integration; no user files or history are modified.
__coterm_u2_escape() {
  local LC_ALL=C
  local __coterm_u2_value="${1-}" __coterm_u2_escaped=''
  local __coterm_u2_index __coterm_u2_character __coterm_u2_code
  for ((__coterm_u2_index = 0; __coterm_u2_index < ${#__coterm_u2_value}; __coterm_u2_index++)); do
    __coterm_u2_character="${__coterm_u2_value:__coterm_u2_index:1}"
    case "$__coterm_u2_character" in
      \\) __coterm_u2_escaped+='\\' ;;
      ';') __coterm_u2_escaped+='\x3b' ;;
      [$'\001'-$'\040'])
        builtin printf -v __coterm_u2_code '%02x' "'$__coterm_u2_character"
        __coterm_u2_escaped+="\\x${__coterm_u2_code}"
        ;;
      *) __coterm_u2_escaped+="$__coterm_u2_character" ;;
    esac
  done
  builtin printf '%s' "$__coterm_u2_escaped"
}

__coterm_u2_prompt_capture() {
  __coterm_u2_last_status=$?
  __coterm_u2_at_prompt=0
  return "${__coterm_u2_last_status:-0}"
}

__coterm_u2_prompt() {
  local __coterm_u2_status="${__coterm_u2_last_status:-$?}"
  if [[ "${__coterm_u2_command_active:-0}" == 1 ]]; then
    builtin printf '\033]633;D;%s\a' "$__coterm_u2_status"
  fi
  __coterm_u2_command_active=0
  builtin printf '\033]633;P;Cwd=%s\a' "$(__coterm_u2_escape "${PWD-}")"
  builtin printf '\033]633;A\a'
  __coterm_u2_at_prompt=1
  return "$__coterm_u2_status"
}

__coterm_u2_preexec() {
  local __coterm_u2_status=$?
  if [[ "${__coterm_u2_at_prompt:-0}" == 1 && "$BASH_COMMAND" != __coterm_u2_prompt_capture ]]; then
    __coterm_u2_at_prompt=0
    __coterm_u2_command_active=1
    local __coterm_u2_command
    __coterm_u2_command="$(HISTTIMEFORMAT= builtin history 1)"
    __coterm_u2_command="${__coterm_u2_command#"${__coterm_u2_command%%[![:space:]]*}"}"
    __coterm_u2_command="${__coterm_u2_command#*[[:digit:]]}"
    __coterm_u2_command="${__coterm_u2_command#  }"
    builtin printf '\033]633;E;%s\a' "$(__coterm_u2_escape "$__coterm_u2_command")"
    builtin printf '\033]633;C\a'
  fi
  return "$__coterm_u2_status"
}

if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == declare\ -a* ]]; then
  PROMPT_COMMAND=(__coterm_u2_prompt_capture "${PROMPT_COMMAND[@]}" __coterm_u2_prompt)
elif [[ -n "${PROMPT_COMMAND:-}" ]]; then
  PROMPT_COMMAND="__coterm_u2_prompt_capture; ${PROMPT_COMMAND}; __coterm_u2_prompt"
else
  PROMPT_COMMAND='__coterm_u2_prompt_capture; __coterm_u2_prompt'
fi
__coterm_u2_original_debug="$(trap -p DEBUG)"
if [[ -n "$__coterm_u2_original_debug" ]]; then
  eval "__coterm_u2_debug_parts=($__coterm_u2_original_debug)"
  trap "__coterm_u2_preexec; ${__coterm_u2_debug_parts[2]}" DEBUG
else
  trap '__coterm_u2_preexec' DEBUG
fi
unset __coterm_u2_original_debug __coterm_u2_debug_parts
PS1="${PS1-}"'\[\033]633;B\a\]'"#;

const ZSH_INTEGRATION: &str = r#"# Coterm U2 OSC 133/633 integration; existing hook arrays remain installed.
__coterm_u2_escape() {
  emulate -L zsh
  local LC_ALL=C
  local __coterm_u2_value="${1-}" __coterm_u2_escaped=''
  local __coterm_u2_character __coterm_u2_code
  local -i __coterm_u2_index
  for ((__coterm_u2_index = 1; __coterm_u2_index <= ${#__coterm_u2_value}; __coterm_u2_index++)); do
    __coterm_u2_character="${__coterm_u2_value[__coterm_u2_index]}"
    case "$__coterm_u2_character" in
      \\) __coterm_u2_escaped+='\\' ;;
      ';') __coterm_u2_escaped+='\x3b' ;;
      [$'\001'-$'\040'])
        builtin printf -v __coterm_u2_code '%02x' "'$__coterm_u2_character"
        __coterm_u2_escaped+="\\x${__coterm_u2_code}"
        ;;
      *) __coterm_u2_escaped+="$__coterm_u2_character" ;;
    esac
  done
  builtin printf '%s' "$__coterm_u2_escaped"
}

__coterm_u2_precmd_capture() {
  typeset -g __coterm_u2_last_status=$?
  return "$__coterm_u2_last_status"
}

__coterm_u2_preexec() {
  typeset -g __coterm_u2_command_active=1
  builtin printf '\033]633;E;%s\a' "$(__coterm_u2_escape "${1-}")"
  builtin printf '\033]633;C\a'
}

__coterm_u2_precmd() {
  local __coterm_u2_status="${__coterm_u2_last_status:-$?}"
  if [[ "${__coterm_u2_command_active:-0}" == 1 ]]; then
    builtin printf '\033]633;D;%s\a' "$__coterm_u2_status"
  fi
  typeset -g __coterm_u2_command_active=0
  builtin printf '\033]633;P;Cwd=%s\a' "$(__coterm_u2_escape "${PWD-}")"
  builtin printf '\033]633;A\a'
  return "$__coterm_u2_status"
}

typeset -ga precmd_functions preexec_functions
precmd_functions=(__coterm_u2_precmd_capture "${precmd_functions[@]}" __coterm_u2_precmd)
preexec_functions+=(__coterm_u2_preexec)
PS1="${PS1-}"$'%{\033]633;B\a%}'"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn bash_forwarding_restores_home_before_selecting_the_real_profile() {
        let script = bash_startup(Some("/original home"), "/original home");
        let restore = script.find("export HOME").expect("HOME restoration");
        let source = script
            .find("builtin . \"$__coterm_u2_source_home/.bash_profile\"")
            .expect("source real bash_profile");
        assert!(restore < source);
        assert!(script.find(".bash_login").expect("bash_login fallback") > source);
        assert!(script.find(".profile").expect("profile fallback") > source);
        assert!(script.contains("builtin history 1"));
        assert!(script.contains("]633;E;"));
        assert!(script.contains("]633;C\\a"));
        assert!(script.contains("]633;D;"));
        assert!(script.contains("]633;P;Cwd="));
        assert!(script.contains("PROMPT_COMMAND=(__coterm_u2_prompt_capture"));
        assert!(script.contains("trap \"__coterm_u2_preexec;"));
        assert!(!script.contains("--rcfile"));

        let unset_script = bash_startup(None, "/passwd/home");
        assert!(unset_script.contains("unset HOME\nif [[ -r"));
    }

    #[test]
    fn zsh_forwarding_covers_each_phase_and_chains_native_hooks() {
        let files = zsh_startup(
            Some("/real zdot dir/user's"),
            "/real home",
            "/tmp/coterm temp",
        );
        assert_eq!(
            files.each_ref().map(|(name, _)| *name),
            [".zshenv", ".zprofile", ".zshrc", ".zlogin"]
        );
        let env = &files[0].1;
        assert!(env.contains("/real zdot dir/user'\"'\"'s"));
        assert!(env.contains("typeset -gx ZDOTDIR=\"$__coterm_u2_user_zdotdir\""));
        assert!(env.contains("source \"$__coterm_u2_user_zdotdir/$__coterm_u2_file\""));
        assert!(env.contains("__coterm_u2_forward_startup .zshenv forward"));
        assert!(files[1].1.contains(".zprofile forward"));
        assert!(files[2].1.contains(".zshrc forward"));

        let login = &files[3].1;
        let forward = login
            .find("__coterm_u2_forward_startup .zlogin final")
            .expect("last startup phase");
        let hooks = login
            .find("precmd_functions=(__coterm_u2_precmd_capture")
            .expect("install hooks after all user config");
        assert!(forward < hooks);
        assert!(login.contains("preexec_functions+=(__coterm_u2_preexec)"));
        assert!(login.contains("__coterm_u2_escape \"${1-}\""));
        assert!(login.contains("]633;E;"));
        assert!(login.contains("]633;C\\a"));
        assert!(login.contains("]633;D;"));
        assert!(login.contains("]633;P;Cwd="));
        assert!(login.contains("${precmd_functions[@]}"));
    }

    #[test]
    fn only_native_bash_and_zsh_own_temporary_startup_resources() {
        let environment = environment(&[("HOME", "/tmp/original-home")]);
        let bash = ShellIntegration::prepare(ShellKind::Bash, &environment)
            .expect("prepare bash integration")
            .expect("bash has integration");
        let path = bash.directory_path().to_owned();
        assert!(path.join(".bash_profile").is_file());
        let mut child_environment = environment.clone();
        bash.apply(&mut child_environment);
        assert_eq!(
            child_environment.get("HOME").map(String::as_str),
            path.to_str()
        );
        drop(bash);
        assert!(!path.exists());

        assert!(
            ShellIntegration::prepare(ShellKind::Fish, &environment)
                .expect("fish needs no integration")
                .is_none()
        );
        assert!(
            ShellIntegration::prepare(ShellKind::Pwsh7, &environment)
                .expect("pwsh keeps its command integration")
                .is_none()
        );
    }

    #[test]
    fn shell_quoting_preserves_spaces_quotes_and_command_separators() {
        assert_eq!(shell_quote("a b;c"), "'a b;c'");
        assert_eq!(
            shell_quote("user's $(unset HOME)"),
            "'user'\"'\"'s $(unset HOME)'"
        );
    }
}
