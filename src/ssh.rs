//! Finds out why an SSH server turned the user's key down, and sets the key a repository
//! signs in with.
//!
//! "Permission denied (publickey)" says nothing about the cause. To find it, GitBro connects
//! once more the way git does, with ssh in verbose and batch mode: the trace says which ssh
//! git runs, whether an agent answered, and which keys went to the server. Batch mode keeps
//! that second attempt from asking anything.

use anyhow::{Context as _, Result};
use std::{
    fmt,
    path::{Path, PathBuf},
};

/// Where the probe stops waiting for the server.
const CONNECT_TIMEOUT_SECS: u32 = 10;

/// git's output when the server accepted none of the keys ssh offered.
#[derive(Debug, Clone)]
pub struct AuthError {
    /// From ssh's "git@github.com: Permission denied (publickey)."; older ssh leaves it out.
    pub host: Option<String>,
    pub output: String,
}

impl AuthError {
    pub fn parse(output: &str) -> Option<AuthError> {
        let line = output
            .lines()
            .find(|l| l.contains("Permission denied (publickey"))?;
        let host = line
            .split_once(": Permission denied")
            .map(|(who, _)| who.trim())
            .map(|who| who.rsplit_once('@').map_or(who, |(_, host)| host))
            .filter(|host| !host.is_empty() && !host.contains(' '))
            .map(str::to_owned);
        Some(AuthError {
            host,
            output: output.to_owned(),
        })
    }

    /// "github.com", or a stand-in when ssh did not name the server.
    pub fn host_name(&self) -> &str {
        self.host.as_deref().unwrap_or("The server")
    }

    pub fn title(&self) -> String {
        format!("{} rejected your SSH key", self.host_name())
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::git::explained(
            &self.title(),
            "Click “Fix SSH key…” to see which keys ssh tried, and pick the one that belongs \
             to your account.",
            &self.output,
        ))
    }
}

impl std::error::Error for AuthError {}

/// A key in `~/.ssh` that has both halves, so its public key can be shown and copied.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyPair {
    pub private: PathBuf,
    /// The file name, e.g. "id_ed25519".
    pub name: String,
    /// "ed25519", "rsa", "ecdsa", …
    pub kind: String,
    /// The comment at the end of the public key, often an email address.
    pub comment: String,
    /// The whole public key line, for the account's key settings.
    pub public: String,
    /// ssh offered it to the server, which turned it down.
    pub rejected: bool,
}

/// Whether ssh reached an agent, and what it held.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Agent {
    Unknown,
    Unreachable,
    Keys(usize),
}

/// What ssh's verbose output tells about one connection attempt.
#[derive(Debug, Default, PartialEq)]
struct Trace {
    /// Microsoft's port of OpenSSH, which talks to the Windows agent service.
    windows_ssh: bool,
    agent: Option<Agent>,
    /// Keys sent to the server: file paths, or the comment of a key from the agent.
    offered: Vec<String>,
    /// The server knows a key, but ssh could not sign with it (a passphrase in batch mode).
    accepted: bool,
}

impl Trace {
    fn parse(output: &str) -> Trace {
        let mut trace = Trace::default();
        for line in output.lines() {
            let line = line.trim();
            let after = |prefix: &str| line.split_once(prefix).map(|(_, rest)| rest.trim());
            if line.starts_with("OpenSSH_for_Windows") {
                trace.windows_ssh = true;
            }
            if line.contains("Could not open a connection to your authentication agent")
                || line.contains("get_agent_identities: ssh_get_authentication_socket")
                || line.contains("Error connecting to agent")
            {
                trace.agent = Some(Agent::Unreachable);
            } else if line.contains("agent contains no identities") {
                trace.agent = Some(Agent::Keys(0));
            } else if let Some(rest) = after("get_agent_identities: agent returned ") {
                let n = rest.split_whitespace().next().and_then(|n| n.parse().ok());
                trace.agent = Some(n.map_or(Agent::Unknown, Agent::Keys));
            }
            // "Offering public key: /home/me/.ssh/id_ed25519 ED25519 SHA256:… explicit"
            let offered = after("Offering public key: ").or_else(|| after("Trying private key: "));
            if let Some(key) = offered.and_then(|rest| rest.split_whitespace().next()) {
                if !trace.offered.iter().any(|k| k == key) {
                    trace.offered.push(key.to_owned());
                }
            }
            if line.contains("Server accepts key") {
                trace.accepted = true;
            }
        }
        trace
    }
}

/// What GitBro found out, and what it can offer to do about it.
#[derive(Debug, Clone)]
pub struct Report {
    pub host: String,
    pub title: String,
    pub explanation: String,
    /// The key pairs in `~/.ssh`, any of which the repository can be set to use.
    pub keys: Vec<KeyPair>,
    /// Where the host keeps an account's SSH keys, for the hosts GitBro knows.
    pub keys_url: Option<&'static str>,
    /// The ssh command this repository already sets for itself (`core.sshCommand`).
    pub configured: Option<String>,
    /// Windows: the agent service holds keys that the ssh git runs cannot reach.
    pub windows_agent_keys: usize,
}

/// Connects once more the way git does to see why the server turned the key down.
pub fn diagnose(path: &Path, err: &AuthError) -> Report {
    let dir = ssh_dir();
    let probe = probe(path, err.host.as_deref());
    let keys = dir.as_deref().map(key_pairs).unwrap_or_default();
    let auth_sock = std::env::var_os("SSH_AUTH_SOCK").is_some_and(|v| !v.is_empty());
    let unreached = |trace: &Trace| {
        cfg!(windows) && !trace.windows_ssh && trace.agent == Some(Agent::Unreachable)
    };
    let configured = crate::git::run(path, &["config", "--local", "--get", "core.sshCommand"])
        .ok()
        .filter(|c| !c.is_empty());
    let mut report = assess(
        err,
        probe.as_ref(),
        keys,
        dir.as_deref(),
        auth_sock,
        |trace| {
            if unreached(trace) {
                windows_agent_keys()
            } else {
                0
            }
        },
    );
    report.configured = configured;
    report
}

/// Reads the probe's trace against the key pairs in `dir`. `windows_agent` counts the keys in
/// the Windows agent service, asked only when the trace shows they could matter.
fn assess(
    err: &AuthError,
    probe: Option<&(bool, String)>,
    mut keys: Vec<KeyPair>,
    dir: Option<&Path>,
    auth_sock: bool,
    windows_agent: impl Fn(&Trace) -> usize,
) -> Report {
    let host = err.host.clone();
    let shown = err.host_name().to_owned();
    let mut trace = probe.map(|(_, out)| Trace::parse(out));
    // OpenSSH asks an agent only where SSH_AUTH_SOCK points, and says nothing when it is
    // unset. Windows' own port talks to the agent service instead.
    if let Some(t) = &mut trace
        && t.agent.is_none()
        && !t.windows_ssh
        && !auth_sock
    {
        t.agent = Some(Agent::Unreachable);
    }

    let mut offered = Vec::new();
    for key in trace.iter().flat_map(|t| &t.offered) {
        let name = file_name(key);
        // ssh names every default key file it tries, the missing ones too.
        let is_file = dir.is_some_and(|d| d.join(name).is_file());
        match keys.iter_mut().find(|k| k.name == name) {
            Some(pair) => pair.rejected = true,
            None if !is_file && looks_like_path(key) => continue,
            None => {}
        }
        offered.push(name.to_owned());
    }

    let windows_agent_keys = trace.as_ref().map_or(0, windows_agent);
    let (title, explanation) = match (probe, &trace) {
        (Some((true, _)), _) => (
            "SSH works again".to_owned(),
            format!("The connection to {shown} succeeded on a second try. Try again."),
        ),
        (_, Some(t)) if t.accepted => (
            "Your SSH key is locked".to_owned(),
            format!(
                "{shown} knows the key, but ssh could not use it without its passphrase. Try \
                 again and enter the passphrase when GitBro asks for it."
            ),
        ),
        _ if windows_agent_keys > 0 => (
            "Git's ssh can't see your agent".to_owned(),
            format!(
                "The Windows SSH agent holds {}, but Git runs its own ssh, which does not see \
                 that agent. Let this repository use Windows' ssh instead.",
                plural(windows_agent_keys, "key", "keys"),
            ),
        ),
        (_, Some(t)) if offered.is_empty() => {
            let agent = match t.agent {
                Some(Agent::Unreachable) => "Git's ssh reaches no SSH agent",
                Some(Agent::Keys(_)) => "the SSH agent holds no key",
                _ => "no SSH agent offered a key",
            };
            let next = if keys.is_empty() {
                " Create one with `ssh-keygen -t ed25519` in a terminal and add its .pub file \
                 to your account."
                    .to_owned()
            } else {
                format!(
                    " Pick the one for {shown} from the {} in ~/.ssh.",
                    plural(keys.len(), "key", "keys")
                )
            };
            (
                format!("No SSH key for {shown}"),
                format!(
                    "ssh had no key to offer: {agent}, and none of the usual key files \
                     (id_ed25519, id_rsa, …) exists.{next}"
                ),
            )
        }
        (_, Some(_)) => (
            err.title(),
            format!(
                "ssh offered {}, and {shown} accepted none of them. Add the public key to your \
                 account, or pick the key that belongs to it.",
                list(&offered),
            ),
        ),
        _ => (
            err.title(),
            format!(
                "Pick the key that belongs to your account on {shown}, or check that it is \
                 added there."
            ),
        ),
    };
    keys.sort_by_key(|k| (!k.rejected, k.name.to_lowercase()));
    Report {
        keys_url: host.as_deref().and_then(keys_url),
        host: shown,
        title,
        explanation,
        keys,
        configured: None,
        windows_agent_keys,
    }
}

/// Lets the repository sign in with `key`, and only with it.
pub fn use_key(path: &Path, key: &Path) -> Result<String> {
    let key = key.to_string_lossy().replace('\\', "/");
    let command = format!("ssh -i {} -o IdentitiesOnly=yes", sh_quote(&key));
    crate::git::run(path, &["config", "--local", "core.sshCommand", &command])
        .context("Could not set the SSH key")?;
    Ok(format!(
        "This repository now signs in with {}.",
        file_name(&key)
    ))
}

/// Lets the repository run Windows' own ssh, which reaches the Windows agent service.
pub fn use_windows_ssh(path: &Path) -> Result<String> {
    let ssh = windows_ssh("ssh.exe").context("Windows' ssh was not found")?;
    let ssh = ssh.to_string_lossy().replace('\\', "/");
    crate::git::run(
        path,
        &["config", "--local", "core.sshCommand", &sh_quote(&ssh)],
    )
    .context("Could not switch to Windows' ssh")?;
    Ok("This repository now uses Windows' ssh and its agent.".into())
}

/// Runs `git ls-remote` against `host` with a verbose ssh that asks nothing, and returns
/// whether it succeeded along with its output. None when the ssh command is not OpenSSH.
fn probe(path: &Path, host: Option<&str>) -> Option<(bool, String)> {
    let configured = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .or_else(|| crate::git::run(path, &["config", "--get", "core.sshCommand"]).ok())
        .or_else(|| std::env::var("GIT_SSH").ok().map(|p| sh_quote(&p)))
        .filter(|c| !c.trim().is_empty());
    let base = configured.unwrap_or_else(|| "ssh".into());
    // PuTTY's plink takes other options.
    if base.to_lowercase().contains("plink") {
        return None;
    }
    let remotes = crate::git::run(path, &["remote", "-v"]).unwrap_or_default();
    let url = remote_url(&remotes, host)?;
    let ssh = format!("{base} -v -o BatchMode=yes -o ConnectTimeout={CONNECT_TIMEOUT_SECS}");
    let out = crate::git::command(path, &["ls-remote", &url, "HEAD"])
        .env("GIT_SSH_COMMAND", ssh)
        .output()
        .ok()?;
    let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stdout));
    Some((out.status.success(), text))
}

/// The first SSH remote URL on `host` in `git remote -v`, or the first SSH remote at all.
fn remote_url(remotes: &str, host: Option<&str>) -> Option<String> {
    let urls: Vec<&str> = remotes
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter(|u| !u.starts_with("http://") && !u.starts_with("https://"))
        .filter(|u| u.contains('@') || u.starts_with("ssh://"))
        .collect();
    let on_host = |u: &str| {
        host.is_some_and(|h| {
            u.contains(&format!("@{h}:"))
                || u.contains(&format!("@{h}/"))
                || u.contains(&format!("//{h}"))
        })
    };
    urls.iter()
        .find(|u| on_host(u))
        .or(urls.first())
        .map(|u| (*u).to_owned())
}

/// Keys in the Windows agent service, through Windows' own ssh-add.
fn windows_agent_keys() -> usize {
    let Some(ssh_add) = windows_ssh("ssh-add.exe") else {
        return 0;
    };
    let mut cmd = std::process::Command::new(ssh_add);
    cmd.arg("-l").stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count(),
        _ => 0,
    }
}

/// A program of Microsoft's OpenSSH, e.g. "ssh.exe", if Windows has it installed.
fn windows_ssh(program: &str) -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    let path = PathBuf::from(root)
        .join("System32")
        .join("OpenSSH")
        .join(program);
    path.is_file().then_some(path)
}

fn ssh_dir() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".ssh"))
}

/// The keys in `dir` that have a public half next to the private one.
fn key_pairs(dir: &Path) -> Vec<KeyPair> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "pub") {
            continue;
        }
        let private = path.with_extension("");
        if !private.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let public = text_of(&bytes).trim().to_owned();
        let mut parts = public.splitn(3, ' ');
        let (Some(kind), Some(_)) = (parts.next(), parts.next()) else {
            continue;
        };
        let comment = parts.next().unwrap_or("").trim().to_owned();
        keys.push(KeyPair {
            name: file_name(&private.to_string_lossy()).to_owned(),
            private,
            kind: key_kind(kind).to_owned(),
            comment,
            public,
            rejected: false,
        });
    }
    keys
}

/// A public key file's text. PowerShell's `>` writes UTF-16 with a byte order mark, so a key
/// copied that way is read too.
fn text_of(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|pair| unit([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// "ssh-ed25519" → "ed25519", "ecdsa-sha2-nistp256" → "ecdsa".
fn key_kind(kind: &str) -> &str {
    let kind = kind.strip_prefix("ssh-").unwrap_or(kind);
    if kind.starts_with("ecdsa") {
        "ecdsa"
    } else if kind.starts_with("sk-") {
        "security key"
    } else {
        kind
    }
}

fn keys_url(host: &str) -> Option<&'static str> {
    match host {
        "github.com" => Some("https://github.com/settings/keys"),
        "gitlab.com" => Some("https://gitlab.com/-/user_settings/ssh_keys"),
        "bitbucket.org" => Some("https://bitbucket.org/account/settings/ssh-keys/"),
        "codeberg.org" => Some("https://codeberg.org/user/settings/keys"),
        _ => None,
    }
}

/// The last component of a path in either slash style, as ssh prints both on Windows.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn looks_like_path(key: &str) -> bool {
    key.contains('/') || key.contains('\\')
}

/// One word for the shell git runs `core.sshCommand` with.
fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    match n {
        1 => format!("one {one}"),
        n => format!("{n} {many}"),
    }
}

/// "a", "a and b", "a, b and c".
fn list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_errors_name_the_host() {
        let err = AuthError::parse(
            "git@github.com: Permission denied (publickey).\r\n\
             fatal: Could not read from remote repository.",
        )
        .unwrap();
        assert_eq!(err.host.as_deref(), Some("github.com"));
        assert_eq!(err.title(), "github.com rejected your SSH key");
        assert!(
            err.to_string()
                .starts_with("github.com rejected your SSH key\n")
        );

        let bare = AuthError::parse("Permission denied (publickey).").unwrap();
        assert_eq!(bare.host, None);
        assert!(AuthError::parse("fatal: not a git repository").is_none());
    }

    #[test]
    fn traces_of_both_ssh_flavors() {
        // Git for Windows' ssh, no agent, no default key files.
        let git_ssh = Trace::parse(
            "OpenSSH_9.9p1, OpenSSL 3.2.3 3 Sep 2024\n\
             debug1: get_agent_identities: ssh_get_authentication_socket: No such file or directory\n\
             debug1: Will attempt key: /c/Users/me/.ssh/id_rsa \n\
             debug1: Trying private key: /c/Users/me/.ssh/id_rsa\n\
             debug1: Trying private key: /c/Users/me/.ssh/id_ed25519\n\
             debug1: No more authentication methods to try.\n\
             git@github.com: Permission denied (publickey).",
        );
        assert!(!git_ssh.windows_ssh);
        assert_eq!(git_ssh.agent, Some(Agent::Unreachable));
        assert_eq!(git_ssh.offered.len(), 2);

        // Windows' ssh with an agent key that the server turns down.
        let win = Trace::parse(
            "OpenSSH_for_Windows_9.5p2, LibreSSL 3.8.2\n\
             debug1: get_agent_identities: agent returned 1 keys\n\
             debug1: Offering public key: me@laptop ED25519 SHA256:abc agent\n\
             debug1: Authentications that can continue: publickey",
        );
        assert!(win.windows_ssh);
        assert_eq!(win.agent, Some(Agent::Keys(1)));
        assert_eq!(win.offered, ["me@laptop"]);
        assert!(!win.accepted);

        let locked = Trace::parse(
            "debug1: Offering public key: C:\\\\Users\\\\me/.ssh/id_ed25519 ED25519 SHA256:x\n\
             debug1: Server accepts key: C:\\\\Users\\\\me/.ssh/id_ed25519 ED25519 SHA256:x",
        );
        assert!(locked.accepted);
        assert_eq!(file_name(&locked.offered[0]), "id_ed25519");
    }

    fn pair(name: &str) -> KeyPair {
        KeyPair {
            private: PathBuf::from(format!("/home/me/.ssh/{name}")),
            name: name.into(),
            kind: "ed25519".into(),
            comment: String::new(),
            public: format!("ssh-ed25519 AAAA {name}"),
            rejected: false,
        }
    }

    fn denied() -> AuthError {
        AuthError::parse("git@github.com: Permission denied (publickey).").unwrap()
    }

    /// Git for Windows' ssh with neither an agent nor a default key file, as on a machine
    /// whose keys all have other names.
    const NO_DEFAULT_KEY: &str = "OpenSSH_9.9p1, OpenSSL 3.2.3 3 Sep 2024\n\
        debug1: identity file /c/Users/me/.ssh/id_rsa type -1\n\
        debug1: Trying private key: /c/Users/me/.ssh/id_rsa\n\
        debug1: Trying private key: /c/Users/me/.ssh/id_ed25519\n\
        git@github.com: Permission denied (publickey).";

    #[test]
    fn no_default_key_offers_the_other_keys() {
        let probe = (false, NO_DEFAULT_KEY.to_owned());
        let keys = vec![pair("work"), pair("home")];
        let report = assess(&denied(), Some(&probe), keys, None, false, |_| 0);
        assert_eq!(report.title, "No SSH key for github.com");
        assert!(
            report
                .explanation
                .contains("Git's ssh reaches no SSH agent")
        );
        assert!(report.explanation.contains("from the 2 keys in ~/.ssh"));
        assert_eq!(report.keys_url, Some("https://github.com/settings/keys"));
        // Sorted by name, none of them tried.
        assert_eq!(report.keys[0].name, "home");
        assert!(report.keys.iter().all(|k| !k.rejected));
    }

    #[test]
    fn keys_the_server_turned_down_come_first() {
        let probe = (
            false,
            "debug1: Offering public key: /home/me/.ssh/work ED25519 SHA256:x explicit\n\
             git@github.com: Permission denied (publickey)."
                .to_owned(),
        );
        let keys = vec![pair("alpha"), pair("work")];
        let report = assess(&denied(), Some(&probe), keys, None, true, |_| 0);
        assert_eq!(report.title, "github.com rejected your SSH key");
        assert!(
            report
                .explanation
                .starts_with("ssh offered work, and github.com accepted")
        );
        assert_eq!(report.keys[0].name, "work");
        assert!(report.keys[0].rejected);
    }

    #[test]
    fn a_windows_agent_out_of_reach_says_so() {
        let probe = (false, NO_DEFAULT_KEY.to_owned());
        let report = assess(&denied(), Some(&probe), Vec::new(), None, false, |_| 2);
        assert_eq!(report.title, "Git's ssh can't see your agent");
        assert_eq!(report.windows_agent_keys, 2);
    }

    #[test]
    fn a_locked_key_and_a_second_success() {
        let locked = (
            false,
            "debug1: Offering public key: /home/me/.ssh/id_ed25519 ED25519 SHA256:x\n\
             debug1: Server accepts key: /home/me/.ssh/id_ed25519 ED25519 SHA256:x"
                .to_owned(),
        );
        let report = assess(&denied(), Some(&locked), Vec::new(), None, true, |_| 0);
        assert_eq!(report.title, "Your SSH key is locked");

        let works = (true, String::new());
        let report = assess(&denied(), Some(&works), Vec::new(), None, true, |_| 0);
        assert_eq!(report.title, "SSH works again");

        let report = assess(&denied(), None, Vec::new(), None, true, |_| 0);
        assert_eq!(report.title, "github.com rejected your SSH key");
    }

    #[test]
    fn picks_the_ssh_remote_on_the_host() {
        let remotes = "origin\thttps://github.com/me/a.git (fetch)\n\
                       work\tgit@gitlab.com:me/a.git (fetch)\n\
                       gh\tgit@github.com:me/a.git (push)";
        assert_eq!(
            remote_url(remotes, Some("github.com")).as_deref(),
            Some("git@github.com:me/a.git")
        );
        assert_eq!(
            remote_url(remotes, Some("example.org")).as_deref(),
            Some("git@gitlab.com:me/a.git")
        );
        assert_eq!(remote_url("origin\thttps://x.org/a (fetch)", None), None);
    }

    #[test]
    fn lists_key_pairs_with_both_halves() {
        let dir = std::env::temp_dir().join(format!("gitbro-ssh-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("work"), "private").unwrap();
        std::fs::write(dir.join("work.pub"), "ssh-ed25519 AAAAC3 me@work\n").unwrap();
        // A public key whose private half is elsewhere, and a file that is no key.
        std::fs::write(dir.join("lonely.pub"), "ssh-rsa AAAAB3 x").unwrap();
        std::fs::write(dir.join("config"), "Host *").unwrap();
        // As PowerShell's `>` writes it: UTF-16 with a byte order mark.
        std::fs::write(dir.join("box"), "private").unwrap();
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(
                "ssh-ed25519 AAAAC3 me@box\r\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        std::fs::write(dir.join("box.pub"), utf16).unwrap();
        let mut keys = key_pairs(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        keys.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].name, "box");
        assert_eq!(keys[0].public, "ssh-ed25519 AAAAC3 me@box");
        assert_eq!(keys[1].name, "work");
        assert_eq!(keys[1].kind, "ed25519");
        assert_eq!(keys[1].comment, "me@work");
        assert_eq!(keys[1].public, "ssh-ed25519 AAAAC3 me@work");
    }

    #[test]
    fn quotes_for_the_shell() {
        assert_eq!(sh_quote("C:/Users/me/.ssh/id"), "'C:/Users/me/.ssh/id'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(list(&["a".into(), "b".into(), "c".into()]), "a, b and c");
    }

    #[test]
    fn use_key_sets_the_repository_ssh_command() {
        let dir = std::env::temp_dir().join(format!("gitbro-ssh-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::git::run(&dir, &["init", "-q"]).unwrap();
        let note = use_key(&dir, Path::new(r"C:\Users\me\.ssh\work")).unwrap();
        let set = crate::git::run(&dir, &["config", "--local", "core.sshCommand"]).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(set, "ssh -i 'C:/Users/me/.ssh/work' -o IdentitiesOnly=yes");
        assert!(note.ends_with("signs in with work."));
    }
}
