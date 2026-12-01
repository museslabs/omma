//! opens links and files in the apps that the desktop has for them, through `xdg-open`. the
//! config file falls back to the app for plain text, as macOS opens it in the text editor,
//! and then to its folder

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::app;

/// opens `target`, a file or a link, in the app the desktop has for it
pub fn open(target: &str) {
    let target = target.to_owned();
    in_background(move || {
        if !xdg_open(Path::new(&target)) {
            log!("can't open {target}: is xdg-open installed?");
        }
    });
}

/// opens the config file, created from the defaults first when it is gone. with no app for
/// it, the app for plain text opens it, or else its folder opens
pub fn open_config(path: &Path) {
    if !app::ensure_config_file(path) {
        return;
    }
    let path = path.to_path_buf();
    in_background(move || {
        if xdg_open(&path) || open_as_text(&path) {
            return;
        }
        let shown = path.parent().is_some_and(xdg_open);
        if shown {
            log!("no app opens {}, so its folder opened", path.display());
        } else {
            log!("can't open {}: is xdg-open installed?", path.display());
        }
    });
}

/// runs `work` on a thread of its own, since opening can wait for the app to start or exit
fn in_background(work: impl FnOnce() + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("omma-open".into())
        .spawn(work);
    if let Err(e) = spawned {
        log!("can't open a file: {e}");
    }
}

/// whether `xdg-open` found an app for `target`
fn xdg_open(target: &Path) -> bool {
    Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// opens `path` in the desktop's app for plain text, from that app's desktop file. false when
/// there is none, or it runs in a terminal
fn open_as_text(path: &Path) -> bool {
    let Ok(query) = Command::new("xdg-mime")
        .args(["query", "default", "text/plain"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let id = String::from_utf8_lossy(&query.stdout).trim().to_owned();
    if id.is_empty() || id.contains('/') {
        return false;
    }
    let Some(entry) = data_dirs()
        .into_iter()
        .find_map(|dir| std::fs::read_to_string(dir.join("applications").join(&id)).ok())
    else {
        return false;
    };
    let Some(mut args) = exec_args(&entry, path) else {
        return false;
    };
    let program = args.remove(0);
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        // waits for the editor, so that it leaves no zombie when it exits
        Ok(mut child) => {
            let _ = child.wait();
            true
        }
        Err(_) => false,
    }
}

/// the folders that hold the desktop's data, such as desktop files and sounds, the user's
/// first, as the XDG base directory spec lists them
pub fn data_dirs() -> Vec<PathBuf> {
    let absolute = |dir: PathBuf| dir.is_absolute().then_some(dir);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .and_then(absolute)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data_home
        .into_iter()
        .chain(data_dirs.split(':').map(PathBuf::from).filter_map(absolute))
        .collect()
}

/// the command line that the desktop entry `entry` runs to open `path`, as the desktop entry
/// spec reads its Exec key. None when it has no command, or runs in a terminal, which omma
/// does not have
fn exec_args(entry: &str, path: &Path) -> Option<Vec<String>> {
    let mut in_entry = false;
    let mut exec = None;
    for line in entry.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "Exec" => exec = Some(value.trim().to_owned()),
                "Terminal" if value.trim() == "true" => return None,
                _ => {}
            }
        }
    }
    let file = path.to_string_lossy().into_owned();
    let mut args = Vec::new();
    let mut takes_file = false;
    for word in split_exec(&exec?)? {
        match word.as_str() {
            "%f" | "%F" | "%u" | "%U" => {
                args.push(file.clone());
                takes_file = true;
            }
            // the icon, name and location of the entry, which an editor can do without
            "%i" | "%c" | "%k" => {}
            _ => args.push(word.replace("%%", "%")),
        }
    }
    if args.is_empty() {
        return None;
    }
    if !takes_file {
        args.push(file);
    }
    Some(args)
}

/// the arguments of an Exec value: spaces part them, and double quotes keep one whole, in
/// which a backslash escapes the next character. None for an unclosed quote
fn split_exec(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                in_word = true;
            }
            '\\' if quoted => word.push(chars.next()?),
            ' ' | '\t' if !quoted => {
                if in_word {
                    args.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            _ => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if in_word {
        args.push(word);
    }
    Some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(lines: &str) -> String {
        format!("[Desktop Entry]\nName=Editor\n{lines}\n[Desktop Action new]\nExec=other\n")
    }

    #[test]
    fn the_file_takes_the_place_of_its_field_code() {
        let path = Path::new("/home/you/.config/omma/config.toml");
        assert_eq!(
            exec_args(&entry("Exec=gnome-text-editor %U"), path),
            Some(vec!["gnome-text-editor".into(), path.display().to_string()])
        );
        assert_eq!(
            exec_args(&entry("Exec=kate -b %u --icon %i"), path),
            Some(vec![
                "kate".into(),
                "-b".into(),
                path.display().to_string(),
                "--icon".into()
            ])
        );
        // with no field code, the file goes last
        assert_eq!(
            exec_args(&entry("Exec=mousepad"), path),
            Some(vec!["mousepad".into(), path.display().to_string()])
        );
    }

    #[test]
    fn an_editor_in_a_terminal_or_with_no_command_is_no_use() {
        let path = Path::new("/tmp/config.toml");
        assert_eq!(exec_args(&entry("Exec=nvim %F\nTerminal=true"), path), None);
        assert_eq!(exec_args(&entry("Name[el]=Κείμενο"), path), None);
        assert_eq!(
            exec_args("[Desktop Action new]\nExec=other %f\n", path),
            None
        );
    }

    #[test]
    fn quotes_keep_an_argument_whole() {
        assert_eq!(
            split_exec(r#""/opt/My Editor/edit" --title "say \"hi\"" %f"#),
            Some(vec![
                "/opt/My Editor/edit".into(),
                "--title".into(),
                r#"say "hi""#.into(),
                "%f".into()
            ])
        );
        assert_eq!(split_exec(r#"edit "open"#), None);
    }
}
