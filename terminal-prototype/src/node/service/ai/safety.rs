//! A granted auto-run still pauses for one confirmation when the specific call
//! cannot be undone or disturbs something the user is actively using. This never
//! loosens a grant: `guarded` only reports when a `Write` should become `Ask`.
//! The existing single-use approval flow binds the answer to this invocation.
use serde_json::Value;

pub(super) fn guarded(id: &str, params: &Value) -> bool {
    match id {
        "system.process.terminate"
        | "system.power.shutdown"
        | "system.power.reboot"
        | "system.power.suspend"
        | "device.lifecycle.exit"
        | "device.connection.disable"
        | "device.update.restart"
        | "terminal.session.close" => true,
        "terminal.command.run" | "terminal.background.start" => {
            params["command"].as_str().is_some_and(destructive_command)
        }
        // Return can submit a previously typed line. A PTY may also interpret
        // control keys immediately, independently of the text in this call.
        "terminal.session.write" => params["input"]
            .as_str()
            .is_some_and(|input| input.chars().any(char::is_control) || destructive_command(input)),
        _ => false,
    }
}

// A conservative prompt for known verbs, not a shell interpreter. Inspect
// nested commands too, but keep flags local to their own command segment.
fn destructive_command(command: &str) -> bool {
    command
        .to_ascii_lowercase()
        .split([';', '|', '&', '(', ')', '\r', '\n'])
        .any(guarded_segment)
}

fn guarded_segment(segment: &str) -> bool {
    let mut service = false;
    let mut removal = "";
    for word in segment.split(|ch: char| ch.is_whitespace() || matches!(ch, '\'' | '"' | '`')) {
        if word.is_empty() {
            continue;
        }
        if word == "--" {
            removal = "";
        }
        if !removal.is_empty() && removal_flag(removal, word) {
            return true;
        }
        // cmd.exe also accepts switches without an intervening space.
        if let Some((name, _)) = word.split_once('/') {
            let verb = name.strip_suffix(".exe").unwrap_or(name);
            if matches!(verb, "taskkill" | "shutdown")
                || (matches!(verb, "del" | "erase" | "rd" | "rmdir")
                    && removal_flag(verb, &word[name.len()..]))
            {
                return true;
            }
        }
        let file = word.rsplit(['/', '\\']).next().unwrap_or_default();
        let verb = file.strip_suffix(".exe").unwrap_or(file);
        match verb {
            "kill" | "killall" | "pkill" | "taskkill" | "stop-process" | "shutdown"
            | "restart-computer" | "stop-computer" | "poweroff" | "reboot" | "halt"
            | "stop-service" | "restart-service" | "diskpart" | "clear-disk" | "format-volume"
            | "format" | "format.com" | "mkfs" => return true,
            _ if verb.starts_with("mkfs.") => return true,
            "systemctl" | "service" | "net" | "net1" | "sc" => service = true,
            "stop" | "restart" | "try-restart" if service => return true,
            "rm" | "remove-item" | "ri" | "del" | "erase" | "rd" | "rmdir" => removal = verb,
            _ => {}
        }
    }
    false
}

fn removal_flag(verb: &str, word: &str) -> bool {
    if matches!(verb, "del" | "erase" | "rd" | "rmdir") && word.starts_with('/') {
        return word
            .split('/')
            .any(|s| s == "s" || (s == "q" && matches!(verb, "del" | "erase")));
    }
    if matches!(word, "-recurse" | "-force" | "-r") {
        return true;
    }
    if verb != "rm" {
        return false;
    }
    word == "--recursive"
        || word.strip_prefix('-').is_some_and(|flags| {
            flags.contains('r') && flags.bytes().all(|b| b"rfidvpwx".contains(&b))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cmd(text: &str) -> bool {
        guarded(
            "terminal.command.run",
            &json!({"device": "local", "command": text}),
        )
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
            "sudo /bin/kill -TERM 1234",
            "sh -c '/usr/bin/rm -rf build'",
            "rm.exe -Rf build",
            "systemctl --user  restart example.service",
            "sc.exe\tstop example",
            "Remove-Item -Path build -Recurse",
            "rd /q /s build",
            "rd/s/q build",
            "Format-Volume -DriveLetter D",
            "Restart-Service example",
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
            "rm /tmp/one.log",         // single file, not recursive
            "Remove-Item .\\note.txt", // single file
            "python skills.py",        // "kill" only inside a word
            "ls -la",
            "git log --format oneline",
            "git log --pretty=format '%s'",
            "cat reboot-notes.md",
            "rm one.log && git branch -r",
            "git branch -r; rm -- one.log",
            "Remove-Item one.log; Get-ChildItem -Force",
            "rm --preserve-root one.log",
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
        assert!(!guarded(
            "terminal.command.run",
            &json!({"device": "local"})
        ));
    }

    #[test]
    fn background_and_interactive_input_use_their_actual_payloads() {
        assert!(guarded(
            "terminal.background.start",
            &json!({"command":"sudo /bin/rm -rf build"})
        ));
        assert!(guarded(
            "terminal.session.write",
            &json!({"input":"Stop-Process -Id 123\r"})
        ));
        assert!(guarded("terminal.session.write", &json!({"input":"\u{3}"})));
        assert!(guarded("terminal.session.write", &json!({"input":"\r"})));
        assert!(guarded(
            "terminal.session.write",
            &json!({"input":"kill 123"})
        ));
        assert!(!guarded(
            "terminal.session.write",
            &json!({"input":"hello"})
        ));
        assert!(guarded("terminal.session.close", &json!({})));
        assert!(!guarded("terminal.session.read", &json!({})));
    }
}
