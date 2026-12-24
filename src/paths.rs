//! Where harnessmux keeps its files. `HARNESSMUX_HOME` puts all of them under one directory (tests, sandboxes).

use std::path::{Path, PathBuf};

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

pub fn home() -> Option<PathBuf> {
    env_dir("HOME").or_else(|| env_dir("USERPROFILE"))
}

fn base(xdg: &str, unix_default: &str, windows: &str, under_home: &str) -> PathBuf {
    if let Some(root) = env_dir("HARNESSMUX_HOME") {
        return root.join(under_home);
    }
    if cfg!(windows) {
        return env_dir(windows).unwrap_or_else(std::env::temp_dir).join("harnessmux");
    }
    env_dir(xdg).or_else(|| home().map(|home| home.join(unix_default))).unwrap_or_else(std::env::temp_dir).join("harnessmux")
}

/// Sessions and their event logs: `~/.local/state/harnessmux` (`%LOCALAPPDATA%\harnessmux` on Windows).
pub fn state_dir() -> PathBuf {
    base("XDG_STATE_HOME", ".local/state", "LOCALAPPDATA", "state")
}

/// Installed adapters: `~/.local/share/harnessmux` (`%LOCALAPPDATA%\harnessmux` on Windows).
pub fn data_dir() -> PathBuf {
    base("XDG_DATA_HOME", ".local/share", "LOCALAPPDATA", "data")
}

/// The user's agent table: `~/.config/harnessmux` (`%APPDATA%\harnessmux` on Windows).
pub fn config_dir() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config", "APPDATA", "config")
}

/// `~/x` becomes the home directory plus `x`.
pub fn expand_home(raw: &str) -> PathBuf {
    match (raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")), home()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(raw),
    }
}

/// The full path of `program`: as given when it has a directory part, else the first match on PATH or in `extra`. On
/// Windows a name without `.exe`, `.com`, `.cmd` or `.bat` finds only `<name>.exe`, `.cmd` or `.bat`: npm puts a shell
/// script `<name>` beside `<name>.cmd`, which Windows can't start.
pub fn find_program(program: &str, extra: &[String]) -> Option<PathBuf> {
    let given = Path::new(program);
    if given.components().count() > 1 {
        return is_executable(given).then(|| given.to_path_buf());
    }
    let path_dirs = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default();
    let startable = |ext: &std::ffi::OsStr| ["exe", "com", "cmd", "bat"].iter().any(|known| ext.eq_ignore_ascii_case(known));
    let names: Vec<String> = if cfg!(windows) && !given.extension().is_some_and(startable) {
        ["exe", "cmd", "bat"].iter().map(|ext| format!("{program}.{ext}")).collect()
    } else {
        vec![program.to_string()]
    };
    path_dirs
        .into_iter()
        .chain(extra.iter().map(|dir| expand_home(dir)))
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_with_a_directory_is_taken_as_given() {
        assert_eq!(find_program("/no/such/program", &[]), None);
        assert_eq!(expand_home("plain"), PathBuf::from("plain"));
    }

    /// npm installs the shell script `x` and `x.cmd` side by side.
    #[cfg(windows)]
    #[test]
    fn windows_finds_the_program_it_can_start_not_the_shell_script_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let extra = [dir.path().display().to_string()];
        let find = |name: &str| find_program(name, &extra);
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("hmux-x", "#!/bin/sh\n");
        assert_eq!(find("hmux-x"), None);

        write("hmux-x.cmd", "@echo got [%~1] [%~2]\r\n");
        let found = find("hmux-x").unwrap();
        assert_eq!(found, dir.path().join("hmux-x.cmd"));
        let output = std::process::Command::new(&found).args(["one", "two words"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "got [one] [two words]", "{output:?}");

        write("hmux-x.exe", "");
        assert_eq!(find("hmux-x"), Some(dir.path().join("hmux-x.exe")));
        for name in ["hmux-x.exe", "hmux-x.cmd", "hmux-x.CMD"] {
            assert_eq!(find(name), Some(dir.path().join(name)));
        }
        write("hmux-1.2.cmd", "");
        assert_eq!(find("hmux-1.2"), Some(dir.path().join("hmux-1.2.cmd")));
    }

    #[cfg(unix)]
    #[test]
    fn unix_finds_the_program_by_its_exact_name() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        for name in ["hmux-x", "hmux-x.cmd", "hmux-y.cmd"] {
            std::fs::write(dir.path().join(name), "").unwrap();
            std::fs::set_permissions(dir.path().join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let extra = [dir.path().display().to_string()];
        assert_eq!(find_program("hmux-x", &extra), Some(dir.path().join("hmux-x")));
        assert_eq!(find_program("hmux-y", &extra), None);
    }
}
