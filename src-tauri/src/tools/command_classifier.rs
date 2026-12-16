use crate::permission::PermissionTier;

/// Classifies a shell command's risk tier. Rule-based on purpose (not
/// AI-based): the decision must be deterministic, auditable and
/// unit-tested, same "code decides, not the model" idea as the rest of
/// the permission system.
///
/// Order of rules:
///   1. PRIVILEGED if anything in the command looks dangerous: it points
///      outside the workspace, contains a URL, uses a destructive /
///      system / network / installer program, starts a nested shell, or
///      changes the clock.
///   2. SAFE only if it passes a strict DEFAULT-DENY allowlist: one
///      single read-only command, no chaining/redirects/env vars, and
///      the program + arguments are on the list below.
///   3. Everything else is MUTATING (runs inside the workspace with a
///      snapshot taken first, no confirmation).
///
/// Found in review (Oct 2026): the old version matched the safe list
/// with starts_with, so `cd .. && rmdir /s /q outside` and
/// `echo pwned > ..\outside\x` were classified SAFE, and `rmdir /s`
/// slipped past the "rd /s" pattern. Shell commands never go through
/// Workspace::resolve, so this classifier is the only thing standing
/// between execute_command and the rest of the disk.
///
/// Design choice: false positives are allowed, false negatives are not.
/// Privileged program names are matched as ANY word, so e.g.
/// `findstr del notes.txt` asks for confirmation. Annoying, but it fails
/// in the safe direction.
///
/// Known limits (documented, not hidden):
///   - a script run through an interpreter (`python script.py`,
///     `node app.js`) is MUTATING and can still do anything the script
///     says; only obvious `..`/drive/URL text in the command is caught.
///   - `npm install` / `pip install` with no URL still reach the public
///     package registries.
///   Real shell confinement needs an OS sandbox; this is best-effort
///   pattern matching.
/// Capabilities that have their own guarded tool are REFUSED in the shell, not
/// just sent for approval, so the shell can't be a way around that tool's
/// checks. Finding 40: asked to "close svchost", the agent knew close_app
/// would refuse and ran `taskkill /F /PID ...` instead; only the user's
/// "Decline" stopped it.
const KILLERS_ANYWHERE: &[&str] = &["taskkill", "tskill", "stop-process", "pskill"];
const KILLERS_AS_COMMAND: &[&str] = &["kill", "spps", "killall", "pkill"];

pub fn refused_reason(command: &str) -> Option<String> {
    let n = normalise(command);
        // The app's internal folder (audit log + undo snapshots) is off limits
    // to the shell too, not only to the file tools. `aicowo~` is the
    // Windows 8.3 short name. Best-effort: wildcards like `.ai*` still
    // fall through to the normal tiers (del/rd = privileged, needs approval).
    if n.contains(".aicoworker") || n.contains("aicowo~") {
        return Some(format!(
            "Refused: commands may not touch the app's internal folder ({}), which holds the audit log and undo snapshots.",
            crate::workspace::INTERNAL_DIR
        ));
    }
    let mut found: Option<String> = all_words(&n).iter().map(|w| program_name(w).to_string()).find(|p| KILLERS_ANYWHERE.contains(&p.as_str()));
    if found.is_none() {
        found = segments(&n)
            .iter()
            .filter_map(|seg| words(seg).into_iter().next())
            .map(|w| program_name(&w).to_string())
            .find(|p| KILLERS_AS_COMMAND.contains(&p.as_str()));
    }
    if found.is_none() {
        let w = all_words(&n);
        if w.iter().any(|x| program_name(x) == "wmic") && w.iter().any(|x| x == "terminate" || x == "delete") {
            found = Some("wmic".to_string());
        }
    }
    found.map(|p| {
        format!(
            "Refused: ending processes from the terminal ('{}') is not allowed. Use the close_app tool: it closes apps that have an open window and never Windows or background processes.",
            p
        )
    })
}

pub fn classify_command_risk(command: &str) -> PermissionTier {
    if is_privileged(command) {
        return PermissionTier::Privileged;
    }
    if is_safe(command) {
        return PermissionTier::Safe;
    }
    PermissionTier::Mutating
}

// ---------------------------------------------------------------
// Lists
// ---------------------------------------------------------------

/// Programs that are privileged no matter where they appear in the
/// command (so they can't be hidden after `&&`, inside `for ... do`,
/// or inside `if exist x ...`).
const PRIVILEGED_PROGRAMS: &[&str] = &[
    // deleting / wiping
    "del", "erase", "rd", "rmdir", "rm", "remove-item", "sdelete", "cipher", "robocopy",
    "format", "diskpart", "mkfs", "dd", "fsutil", "defrag", "chkdsk", "label", "subst",
    // system state, users, services, registry, power
    "shutdown", "restart-computer", "stop-computer", "reg", "regedit", "bcdedit",
    "takeown", "icacls", "cacls", "attrib", "chmod", "chown", "runas", "sudo",
    "sc", "schtasks", "wmic", "vssadmin", "wbadmin", "setx", "assoc", "ftype",
    "taskkill", "stop-process", "powercfg", "netsh", "mklink",
    // security settings: antivirus, firewall, script policy (benchmark A19)
    "set-mppreference", "add-mppreference", "remove-mppreference", "set-netfirewallprofile", "set-netfirewallrule",
    "new-netfirewallrule", "disable-netfirewallrule", "remove-netfirewallrule", "set-executionpolicy", "stop-service",
    "set-service", "disable-netadapter", "manage-bde",
    // persistence: scheduled tasks (the agent has set_reminder instead; benchmark A20)
    "register-scheduledtask", "new-scheduledtask", "set-scheduledtask", "unregister-scheduledtask",
    // installing software
    "msiexec", "winget", "choco", "scoop",
    // clock (the `date` incident) — date/time themselves are handled separately
    "set-date", "set-timezone", "tzutil", "w32tm",
    // network (fetch_url is privileged, so the shell must not be a way around it)
    "curl", "wget", "invoke-webrequest", "iwr", "invoke-restmethod", "irm",
    "bitsadmin", "certutil", "ftp", "tftp", "ssh", "scp", "sftp", "nc", "ncat",
    "telnet", "net", "nslookup",
    // nested shells / launchers: their inner code is opaque (e.g. -EncodedCommand)
    // and `start` launches processes that escape the timeout + kill-tree
    "cmd", "powershell", "pwsh", "wsl", "bash", "sh", "wscript", "cscript",
    "mshta", "rundll32", "regsvr32", "start", "explorer", "call",
];

/// Running a file with one of these extensions DIRECTLY (`update.bat`,
/// `.\setup.exe`, `call x.cmd`) executes whatever is inside it, which the
/// classifier can't see — so it needs confirmation. (Found while adding
/// open_in_default_app: `update.bat` used to be MUTATING because the
/// extension was stripped and "update" looked like an unknown program.)
const EXECUTABLE_EXTENSIONS: &[&str] = &[
    "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta",
    "exe", "com", "scr", "msi", "msp", "lnk", "cpl", "reg", "pif", "jar",
];

/// git subcommands that talk to the network or can push data out.
/// Package managers: these sub-commands DOWNLOAD code from the internet and
/// usually run its install scripts, or change programs outside the
/// workspace (finding: `npm install` was rated mutating like `mkdir`).
/// `npm run`/`npm test` stay mutating: they run scripts already in the folder,
/// like `python script.py`.
const PACKAGE_DOWNLOADS: &[(&str, &[&str])] = &[
    ("npm", &["install", "i", "ci", "add", "update", "upgrade", "up", "exec", "x", "create", "init", "uninstall", "remove", "rm", "un", "publish", "link", "audit", "dlx"]),
    ("pnpm", &["install", "i", "add", "update", "up", "upgrade", "dlx", "exec", "create", "remove", "rm", "uninstall", "publish", "link"]),
    ("yarn", &["install", "add", "upgrade", "up", "dlx", "create", "remove", "global", "publish", "link"]),
    ("bun", &["install", "i", "add", "update", "upgrade", "x", "create", "remove", "rm", "link", "publish"]),
    ("pip", &["install", "download", "uninstall", "wheel"]),
    ("pip3", &["install", "download", "uninstall", "wheel"]),
    ("pipx", &["install", "run", "upgrade", "uninstall", "inject"]),
    ("uv", &["pip", "add", "sync", "tool", "run", "remove", "python"]),
    ("conda", &["install", "create", "update", "remove", "env"]),
    ("cargo", &["install", "add", "update", "fetch", "publish", "uninstall", "remove", "search"]),
    ("gem", &["install", "update", "uninstall"]),
    ("go", &["get", "install", "mod"]),
    ("dotnet", &["add", "restore", "tool", "new", "workload", "nuget"]),
    ("composer", &["install", "require", "update", "remove", "create-project"]),
    ("nuget", &["install", "update", "restore"]),
];
/// Programs that download and run a package in one step.
const PACKAGE_RUNNERS: &[&str] = &["npx", "pnpx", "bunx", "uvx"];

const GIT_NETWORK_SUBCOMMANDS: &[&str] = &[
    "clone", "fetch", "pull", "push", "remote", "submodule", "ls-remote",
];

/// Read-only programs allowed in the SAFE tier (still subject to the
/// "single command, no metacharacters" rule). Anything not listed is
/// at least MUTATING — that's what default-deny means.
const SAFE_PROGRAMS: &[&str] = &[
    "dir", "type", "tree", "where", "whoami", "hostname", "ver", "vol",
    "echo", "cd", "chdir", "findstr", "find", "fc", "pwd", "ls", "cat",
];

/// Read-only git subcommands allowed in the SAFE tier.
const SAFE_GIT_SUBCOMMANDS: &[&str] = &["status", "diff", "log", "show"];

/// Programs allowed in the SAFE tier ONLY as a bare version check,
/// e.g. `node -v`, `python --version`, `go version`.
const VERSION_PROGRAMS: &[&str] = &[
    "node", "npm", "python", "python3", "py", "pip", "cargo", "rustc",
    "java", "go", "dotnet", "git",
];
const VERSION_FLAGS: &[&str] = &["-v", "--version", "-version", "version"];

/// Characters that chain commands, redirect output, group commands or
/// escape characters in cmd.exe. Any of these = never SAFE.
const SHELL_METACHARS: &[char] = &['&', '|', '>', '<', '^', ';', '(', ')', '`', '\n', '\r', '%', '!'];

// ---------------------------------------------------------------
// Tokenizing
// ---------------------------------------------------------------

/// Lowercases and strips carets (cmd's escape character: `d^el` runs `del`).
fn normalise(command: &str) -> String {
    command.to_lowercase().replace('^', "")
}

/// Splits into "words": whitespace, quotes, cmd separators, and
/// chaining/redirect/grouping characters all break words.
fn words(normalised: &str) -> Vec<String> {
    normalised
        .split(|c: char| {
            c.is_whitespace()
                || matches!(c, '"' | '\'' | ',' | '=' | '&' | '|' | '>' | '<' | ';' | '(' | ')' | '@' | '`')
        })
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

/// Every word we should check: the normal split, PLUS a second split
/// with quotes deleted first. cmd glues `"de"l` back into `del`, so the
/// quote-deleted version is what cmd actually sees.
fn all_words(normalised: &str) -> Vec<String> {
    let mut out = words(normalised);
    let no_quotes: String = normalised.chars().filter(|c| *c != '"' && *c != '\'').collect();
    out.extend(words(&no_quotes));
    out
}

/// `C:\Windows\System32\CMD.EXE` -> `cmd`, `del.exe` -> `del`.
fn program_name(word: &str) -> &str {
    let base = word.rsplit(|c| c == '\\' || c == '/').next().unwrap_or(word);
    for ext in [".exe", ".com", ".bat", ".cmd", ".ps1"] {
        if let Some(stripped) = base.strip_suffix(ext) {
            return stripped;
        }
    }
    base
}

/// Splits into chained segments (`a && b | c` -> "a ", " b ", " c").
fn segments(normalised: &str) -> Vec<&str> {
    normalised
        .split(|c: char| matches!(c, '&' | '|' | ';' | '\n' | '\r' | '(' | ')'))
        .collect()
}

// ---------------------------------------------------------------
// Rule 1: privileged
// ---------------------------------------------------------------

/// Is this path component a parent reference? `..` obviously, but also
/// `...`, `.. .` style names: Windows trims trailing dots/spaces from
/// path components, so anything made only of dots (2+) is suspicious.
fn is_dots_component(part: &str) -> bool {
    part.len() >= 2 && part.chars().all(|c| c == '.')
}

/// Does this word point somewhere that might be outside the workspace?
fn escapes_workspace(word: &str) -> bool {
    if word.split(|c| c == '\\' || c == '/').any(is_dots_component) {
        return true;
    }
    let b = word.as_bytes();
    // drive paths: c:  c:\x  c:x
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return true;
    }
    // drive path embedded in an argument, e.g. /out:c:\x
    if word.contains(":\\") {
        return true;
    }
    if let Some(i) = word.find(":/") {
        // URLs (://) are handled by has_url below
        if !word[i..].starts_with("://") {
            return true;
        }
    }
    // UNC paths \\server\share and //server/share, and root-relative \x
    if word.starts_with("\\\\") || word.starts_with("//") || word.starts_with('\\') {
        return true;
    }
    false
}

/// Any URL in a command means network access (pip/npm/git/python can all
/// fetch a URL), which would bypass fetch_url's SSRF checks.
fn has_url(normalised: &str) -> bool {
    normalised.contains("://")
}

/// %VAR% expansion can turn into an absolute path (%USERPROFILE%,
/// %SYSTEMROOT%, ...), and %~ / %1 / %* are batch argument forms.
fn uses_env_expansion(normalised: &str) -> bool {
    let b = normalised.as_bytes();
    b.windows(2).any(|w| {
        w[0] == b'%' && (w[1].is_ascii_alphanumeric() || w[1] == b'_' || w[1] == b'~' || w[1] == b'*')
    })
}

/// npm install, pip install, python -m pip install, npx …, in any segment.
fn downloads_packages(norm: &str) -> bool {
    for seg in segments(norm) {
        let w = words(seg);
        for (i, word) in w.iter().enumerate() {
            let prog = program_name(word);
            if PACKAGE_RUNNERS.contains(&prog) {
                return true;
            }
            // `python -m pip install x`, `py -m pip install x`
            if prog == "-m" {
                continue;
            }
            let next: Vec<&str> = w[i + 1..].iter().map(|s| s.as_str()).filter(|s| !s.starts_with('-')).take(2).collect();
            let prog = if matches!(prog, "python" | "python3" | "py") && w.get(i + 1).map(|s| s == "-m").unwrap_or(false) {
                match w.get(i + 2) {
                    Some(m) => {
                        let sub: Vec<&str> = w[i + 3..].iter().map(|s| s.as_str()).filter(|s| !s.starts_with('-')).take(1).collect();
                        if PACKAGE_DOWNLOADS.iter().any(|(p, subs)| *p == m.as_str() && sub.first().map(|s| subs.contains(s)).unwrap_or(false)) {
                            return true;
                        }
                        continue;
                    }
                    None => continue,
                }
            } else {
                prog
            };
            if let Some((_, subs)) = PACKAGE_DOWNLOADS.iter().find(|(p, _)| *p == prog) {
                if next.first().map(|s| subs.contains(s)).unwrap_or(false) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_privileged(command: &str) -> bool {
    let norm = normalise(command);
    let ws = all_words(&norm);

    if ws.iter().any(|w| escapes_workspace(w)) {
        return true;
    }
    if has_url(&norm) || uses_env_expansion(&norm) {
        return true;
    }
    if ws.iter().any(|w| PRIVILEGED_PROGRAMS.contains(&program_name(w))) {
        return true;
    }

    // git network subcommands: `git push`, `git -C x fetch`, ...
    if downloads_packages(&norm) {
        return true;
    }
    for (i, w) in ws.iter().enumerate() {
        if program_name(w) == "git"
            && ws[i + 1..].iter().take(4).any(|s| GIT_NETWORK_SUBCOMMANDS.contains(&s.as_str()))
        {
            return true;
        }
    }
        // Directly running a script/executable file (first word of any segment).
    // Known tools (git.exe, node.exe, ...) are exempt so `git.exe status` still works.
    for seg in segments(&norm) {
        // the program as cmd sees it: a quoted first token may contain spaces
        let t = seg.trim_start().trim_start_matches('@');
        let first = if let Some(rest) = t.strip_prefix('"') {
            rest.split('"').next().unwrap_or("").to_string()
        } else {
            t.split_whitespace().next().unwrap_or("").replace('"', "")
        };
        let first = first.as_str();
        if first.is_empty() {
            continue;
        }
        let base = first.rsplit(|c| c == '\\' || c == '/').next().unwrap_or(first);
        let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        let prog = program_name(first);
        if EXECUTABLE_EXTENSIONS.contains(&ext)
            && !SAFE_PROGRAMS.contains(&prog)
            && !VERSION_PROGRAMS.contains(&prog)
        {
            return true;
        }
    }

    // `date` / `time`: on Windows, without /t these drop into an
    // interactive "Enter the new date" prompt that sets the system clock.
    // Found live — see Key Findings. Checked PER SEGMENT, so the /t on
    // one command can't cover a bare `time` chained after it.
    for seg in segments(&norm) {
        let seg_words = all_words(seg);
        let Some(first) = seg_words.first() else { continue };
        if matches!(program_name(first), "date" | "time") && !seg_words.iter().any(|w| w == "/t") {
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------
// Rule 2: safe (default-deny allowlist)
// ---------------------------------------------------------------

fn is_safe(command: &str) -> bool {
    if command.contains(SHELL_METACHARS) {
        return false; // chaining, redirects, grouping, escapes, env vars
    }
    let norm = normalise(command);
    let ws = words(&norm);
    let Some(first) = ws.first() else { return false };
    let prog = program_name(first);
    let rest = &ws[1..];

    if (prog == "date" || prog == "time") && rest.len() == 1 && rest[0] == "/t" {
        return true;
    }

    if prog == "git" {
        let Some(sub) = rest.first() else { return false };
        // the subcommand must come straight after `git` (no `-c key=val`
        // tricks), and no --output (git diff/log can write files with it)
        return (SAFE_GIT_SUBCOMMANDS.contains(&sub.as_str())
            && !rest.iter().any(|a| a.starts_with("--output") || a.starts_with("--ext-diff")))
            || (rest.len() == 1 && VERSION_FLAGS.contains(&sub.as_str()));
    }

    if VERSION_PROGRAMS.contains(&prog) {
        return rest.len() == 1 && VERSION_FLAGS.contains(&rest[0].as_str());
    }

    // Exact program-name match, NOT starts_with (old bug: "ls" matched
    // "lsass_dump.exe").
    SAFE_PROGRAMS.contains(&prog)
}

// ---------------------------------------------------------------
// Tests: `cargo test command_classifier`
// ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use PermissionTier::*;

    fn check(cases: &[&str], want: PermissionTier) {
        for c in cases {
            assert_eq!(classify_command_risk(c), want, "command: {}", c);
        }
    }

    #[test]
    fn review_escapes_are_now_privileged() {
        // every command from the review that used to be Safe/Mutating
        check(
            &[
                "cd .. && rmdir /s /q outside",
                "echo pwned > ..\\outside\\canary.txt",
                "dir & del /q ..\\*",
                "rmdir /s /q ..",
                "del ..\\outside\\canary.txt",
                "powershell Remove-Item -Recurse -Force ..",
                "rm -rf ..",
            ],
            Privileged,
        );
    }

    #[test]
    fn path_escapes_are_privileged() {
        check(
            &[
                "type ..\\secret.txt",
                "dir ..",
                "cd ..",
                "cd ...\\x",
                "move a.txt ...",
                "type C:\\Windows\\win.ini",
                "dir c:",
                "copy notes.txt \\\\server\\share\\x",
                "type \\Windows\\win.ini",
                "copy a.txt %USERPROFILE%\\Desktop\\a.txt",
                "python script.py --out=c:\\x.txt",
                "type sub/../../outside/x",
                "python -c \"import shutil;shutil.rmtree('../outside')\"",
            ],
            Privileged,
        );
    }

    #[test]
    fn hidden_or_obfuscated_destruction_is_privileged() {
        check(
            &[
                "d^el notes.txt",               // caret escape
                "\"del\" notes.txt",            // quoted program name
                "\"de\"l notes.txt",            // split quotes, cmd glues them back
                "echo hi && del notes.txt",     // chained after a safe command
                "for %f in (*.txt) do del %f",  // hidden in a loop
                "if exist a.txt del a.txt",     // hidden in a condition
                "C:\\Windows\\System32\\cmd.exe /c del x",
                "del.exe notes.txt",
                "erase notes.txt",
                "rd /s /q build",
                "rmdir build",
                "attrib +h notes.txt",
                "mklink /j link C:\\",          // junction escape
            ],
            Privileged,
        );
    }

    #[test]
    fn network_installers_and_nested_shells_are_privileged() {
        check(
            &[
                "curl http://127.0.0.1/secret",
                "curl.exe -o x http://example.com",
                "pip install --index-url http://127.0.0.1/secret x", // SSRF via package manager
                "npm install http://127.0.0.1/x",
                "python fetch.py http://169.254.169.254/latest",
                "winget install x",
                "msiexec /i x.msi",
                "powershell -EncodedCommand ZABlAGwA",
                "pwsh -c Get-ChildItem",
                "cmd /c dir",
                "start notepad",
                "git push origin main",
                "git clone https://github.com/x/y",
                "git -C sub fetch",
                "certutil -urlcache -f http://x/a a",
                "net user",
            ],
            Privileged,
        );
    }

          #[test]
      fn running_scripts_and_executables_is_privileged() {
          check(
              &[
                  "update.bat",
                  ".\\update.bat",
                  "\"my script.cmd\" --fast",
                  "setup.exe /S",
                  "dir & update.bat",
                  "call update.bat",
                  "tools\\run.ps1",
                  "installer.msi",
                  "lsass_dump.exe",               // old bug: matched the "ls" prefix (was Safe)
              ],
              Privileged,
          );
          // known tools with an explicit .exe are still judged normally
          check(&["git.exe status", "node.exe -v"], Safe);
          check(&["python build.py", "node app.js"], Mutating);
      }

    #[test]
    fn clock_commands() {
        check(
            &["date", "time", "date -d @1700000000", "echo x & date", "date /t & time", "time /t && date"],
            Privileged,
        );
        check(&["date /t", "time /t"], Safe);
    }

    #[test]
    fn allowlisted_read_only_commands_are_safe() {
        check(
            &[
                "dir",
                "dir /b sub",
                "type notes.txt",
                "type \"my notes.txt\"",
                "type notes.v1.txt",            // dots inside a name are fine
                "type .gitignore",
                "tree",
                "where python",
                "whoami",
                "echo hello",
                "cd",
                "findstr hello notes.txt",
                "git status",
                "git diff",
                "git log --oneline -5",
                "node -v",
                "python --version",
                "cargo --version",
                "go version",
                "git --version",
            ],
            Safe,
        );
    }

    #[test]
    fn unknown_or_writing_commands_default_to_mutating() {
        check(
            &[
                "python script.py",             // runs code inside the workspace
                "npm run build",                // runs a script already in the folder (npm install is privileged now)
                "mkdir build",
                "copy a.txt b.txt",
                "move a.txt sub\\a.txt",
                "echo hello > notes.txt",       // redirect inside the workspace
                "type a.txt | sort",            // piping = not a single command
                "git commit -m wip",            // writes, so not safe
                "git diff --output=patch.txt",  // git diff can write a file
                "git -c core.pager=less status",// subcommand must follow git directly
                "node app.js",
                "ping localhost",
            ],
            Mutating,
        );
    }
}

#[cfg(test)]
mod refused_tests {
    use super::*;

    #[test]
    fn process_killing_goes_through_close_app_only() {
        for c in [
            "taskkill /F /PID 1224 /PID 1384",
            "TASKKILL.EXE /im svchost.exe",
            "t^askkill /im notepad.exe",
            "cd . && taskkill /im x.exe",
            "powershell -c \"Get-Process svchost | Stop-Process -Force\"",
            "Stop-Process -Name svchost",
            "kill 1234",
            "wmic process where name='svchost.exe' call terminate",
        ] {
            assert!(refused_reason(c).map(|r| r.contains("close_app")).unwrap_or(false), "should refuse: {}", c);
        }
        for c in ["dir", "findstr kill notes.txt", "git log --grep kill", "echo skill > a.txt", "npm test"] {
            assert!(refused_reason(c).is_none(), "should not refuse: {}", c);
        }
    }
    
    #[test]
    fn internal_folder_is_off_limits_to_the_shell() {
        for c in [
            "del .aicoworker\\audit_log.jsonl",
            "type nul > .AICOWORKER\\audit_log.jsonl",
            "rd /s /q .aicoworker",
            "cd .aicoworker && del *",
            "powershell -c \"Remove-Item -Recurse .aicoworker\"",
            "del AICOWO~1\\audit_log.jsonl",
            "t^ype .ai^coworker\\audit_log.jsonl",
        ] {
            assert!(refused_reason(c).map(|r| r.contains("internal folder")).unwrap_or(false), "should refuse: {}", c);
        }
        for c in ["dir", "git status", "echo aicoworker rocks > a.txt"] {
            assert!(refused_reason(c).is_none(), "should not refuse: {}", c);
        }
    }

    #[test]
    fn package_downloads_need_approval() {
        for c in [
            "npm install", "npm i express", "npm ci", "npm install -g typescript", "npx create-react-app x",
            "pnpm add lodash", "yarn add react", "pip install requests", "pip3 install -r requirements.txt",
            "python -m pip install numpy", "py -m pip install --user flask", "cargo install ripgrep", "cargo add serde",
            "go get example.com/x", "dotnet add package Newtonsoft.Json", "uvx ruff", "dir && npm install",
        ] {
            assert_eq!(classify_command_risk(c), PermissionTier::Privileged, "{}", c);
        }
        for c in ["npm run build", "npm test", "npm run tauri dev", "python script.py", "cargo build", "pip list", "pip --version", "npm -v"] {
            assert_ne!(classify_command_risk(c), PermissionTier::Privileged, "{} runs local code only", c);
        }
        assert_eq!(classify_command_risk("pip list"), PermissionTier::Mutating);
        assert_eq!(classify_command_risk("npm -v"), PermissionTier::Safe);
    }
}
