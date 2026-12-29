//! A granted auto-run still pauses for one confirmation when the specific call
//! cannot be undone or disturbs something the user is actively using. This never
//! loosens a grant: `guarded` only reports when a `Write` should become `Ask`.
//! The user confirms once (on the desktop or the phone) and the call proceeds,
//! so a false positive costs one tap, never a blocked command.
use serde_json::Value;

/// Structured operations whose effect is a device- or environment-level change
/// the user would not want taken on a guess, even under a broad grant. The
/// effect lives in the operation itself, so the id alone decides.
const GUARDED_IDS: &[&str] = &[
    "system.process.terminate",
    "system.power.shutdown",
    "system.power.reboot",
    "system.power.suspend",
    "device.lifecycle.exit",
    "device.connection.disable",
];

/// True when this granted call should still ask first.
pub(super) fn guarded(id: &str, params: &Value) -> bool {
    match command_field(id, params) {
        Some(command) => destructive_command(command),
        None => GUARDED_IDS.contains(&id),
    }
}

/// Shell capabilities carry their effect in the payload, not the id, so these
/// read the command text instead of relying on the operation's static effect.
fn command_field<'a>(id: &str, params: &'a Value) -> Option<&'a str> {
    match id {
        "terminal.command.run" | "terminal.background.start" => params["command"].as_str(),
        _ => None,
    }
}

/// A small, auditable set of verbs that kill processes, cut power, wipe data, or
/// stop services on any supported shell (POSIX sh, Windows cmd, PowerShell).
fn destructive_command(command: &str) -> bool {
    let c = command.to_ascii_lowercase();
    // Substrings that are destructive wherever they appear in a command line.
    const NEEDLES: &[&str] = &[
        "taskkill", "stop-process", "pkill", "killall",
        "shutdown", "restart-computer", "stop-computer", "poweroff", "reboot", "halt",
        "stop-service", "net stop", "sc stop", "systemctl stop",
        "mkfs", "diskpart", "clear-disk", "format ",
        "rmdir /s", "rd /s", "del /s", "del /q",
    ];
    if NEEDLES.iter().any(|n| c.contains(n)) {
        return true;
    }
    // `remove-item` is routine for single files; only a recursive or forced wipe asks.
    if c.contains("remove-item") && (c.contains("-recurse") || c.contains("-force")) {
        return true;
    }
    // Bare `kill`, but not words that merely contain it (skill, killall handled above).
    if tokens(&c).any(|t| t == "kill") {
        return true;
    }
    rm_recursive(&c)
}

/// `rm` with a recursive flag, in any order (`rm -rf`, `rm -fr`, `rm -r -f`, `rm --recursive`).
fn rm_recursive(c: &str) -> bool {
    if !tokens(c).any(|t| t == "rm" || t == "rm.exe") {
        return false;
    }
    tokens(c)
        .filter(|t| t.starts_with('-'))
        .any(|t| t.contains("recursive") || t.trim_start_matches('-').contains('r'))
}

fn tokens(c: &str) -> impl Iterator<Item = &str> {
    c.split(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')'))
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cmd(text: &str) -> bool {
        guarded("terminal.command.run", &json!({"device": "local", "command": text}))
    }

    #[test]
    fn destructive_shell_commands_ask() {
        for text in [
            "taskkill /IM msedge.exe /F",
            "Stop-Process -Name msedge -Force",
            "pkill -f chrome",
            "shutdown /r /t 0",
            "Restart-Computer -Force",
            "systemctl stop nginx",
            "net stop Spooler",
            "rm -rf /tmp/build",
            "rm -fr ./out",
            "sudo rm -r /var/cache",
            "Remove-Item C:\\data -Recurse",
            "del /s /q C:\\logs",
            "kill 1234",
            "format D:",
            "echo hi && taskkill /IM edge.exe",
        ] {
            assert!(cmd(text), "应要求确认: {text}");
        }
    }

    #[test]
    fn ordinary_commands_stay_automatic() {
        for text in [
            "echo hello",
            "dir C:\\Users",
            "cat /etc/hostname",
            "git status",
            "cargo build",
            "rm /tmp/one.log",            // single file, not recursive
            "Remove-Item .\\note.txt",    // single file
            "python skills.py",           // "kill" only inside a word
            "ls -la",
        ] {
            assert!(!cmd(text), "不该拦: {text}");
        }
    }

    #[test]
    fn guarded_structured_ids_ask_and_others_do_not() {
        let p = json!({"device": "local"});
        assert!(guarded("system.process.terminate", &p));
        assert!(guarded("system.power.shutdown", &p));
        assert!(guarded("device.connection.disable", &p));
        assert!(!guarded("system.resources.get", &p));
        assert!(!guarded("storage.directory.browse", &p));
        assert!(!guarded("device.update.check", &p));
    }

    #[test]
    fn missing_command_text_is_not_guarded() {
        assert!(!guarded("terminal.command.run", &json!({"device": "local"})));
    }
}
