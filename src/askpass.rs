//! Lets git and ssh ask the user for a login although GitBro has no terminal.
//!
//! Both run the program named in `GIT_ASKPASS` / `SSH_ASKPASS` with the prompt as its only
//! argument and read the answer from its stdout. GitBro names its own binary there. Started
//! that way, it forwards the prompt to the running window, which shows a sign-in dialog, and
//! prints what the user entered. A cancelled dialog exits with status 1, and git gives up on
//! the operation.
//!
//! Whoever reaches the window can put a password prompt in front of the user. So every
//! request carries a random token that only git's environment knows, and on Unix the prompt
//! travels over a socket in a directory only this user can enter. Windows has no such
//! socket in the standard library: there it travels over TCP on 127.0.0.1, and the token is
//! what keeps other programs out.

#[cfg(not(unix))]
use std::net::{TcpListener as Listener, TcpStream as Stream};
#[cfg(unix)]
use std::os::unix::{
    fs::DirBuilderExt,
    net::{UnixListener as Listener, UnixStream as Stream},
};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    net::Shutdown,
    sync::mpsc,
    time::Duration,
};

/// Set on git's environment; its presence turns the GitBro binary into the askpass helper.
/// It names the socket (Unix) or the address on 127.0.0.1 (elsewhere) of the window.
pub const SOCKET_ENV: &str = "GITBRO_ASKPASS_SOCKET";
/// The secret a request must start with.
pub const TOKEN_ENV: &str = "GITBRO_ASKPASS_TOKEN";

/// Leads a reply that carries an answer. A reply without it means the user cancelled, so an
/// empty answer (an SSH key without passphrase) stays distinct from a cancel.
const ANSWER: u8 = 1;

/// Token, newline, prompt. Real prompts are a line or two.
const MAX_REQUEST: u64 = 16 * 1024;

/// A prompt waiting for the user. Dropping it unanswered counts as a cancel.
pub struct Request {
    pub prompt: String,
    reply: mpsc::Sender<Option<String>>,
}

impl Request {
    pub fn answer(self, answer: Option<String>) {
        let _ = self.reply.send(answer);
    }
}

/// Runs the helper side and exits if git started this process as its askpass program.
pub fn run_if_helper() {
    let Some(endpoint) = std::env::var_os(SOCKET_ENV) else {
        return;
    };
    let token = std::env::var(TOKEN_ENV).unwrap_or_default();
    let mut args = std::env::args().skip(1);
    let (Some(prompt), None) = (args.next(), args.next()) else {
        return;
    };
    let code = match ask(&endpoint, &token, &prompt) {
        Ok(Some(answer)) => {
            println!("{answer}");
            0
        }
        Ok(None) => 1,
        Err(err) => {
            eprintln!("gitbro askpass: {err}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(unix)]
fn connect(endpoint: &OsStr) -> io::Result<Stream> {
    Stream::connect(endpoint)
}

#[cfg(not(unix))]
fn connect(endpoint: &OsStr) -> io::Result<Stream> {
    let addr = endpoint
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad askpass address"))?;
    Stream::connect(addr)
}

/// Sends `prompt` to the window listening at `endpoint` and waits for the user's answer.
fn ask(endpoint: &OsStr, token: &str, prompt: &str) -> io::Result<Option<String>> {
    let mut stream = connect(endpoint)?;
    stream.write_all(format!("{token}\n{prompt}").as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply)?;
    Ok(match reply.split_first() {
        Some((&ANSWER, answer)) => Some(String::from_utf8_lossy(answer).into_owned()),
        _ => None,
    })
}

/// Starts listening for prompts and returns the variables git's environment needs to reach
/// it. `on_request` runs on a background thread, once per prompt, one prompt at a time.
pub fn listen(
    on_request: impl Fn(Request) + Send + 'static,
) -> io::Result<Vec<(&'static str, OsString)>> {
    let (listener, endpoint) = bind()?;
    let token = new_token();
    let expected = token.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            // Prompts are served one after another; git never asks two things at once.
            let _ = serve(stream, &expected, &on_request);
        }
    });
    Ok(vec![(SOCKET_ENV, endpoint), (TOKEN_ENV, token.into())])
}

#[cfg(unix)]
fn bind() -> io::Result<(Listener, OsString)> {
    use std::path::PathBuf;
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("gitbro-{}", std::process::id()));
    // A leftover from an earlier process with the same id.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let socket = dir.join("askpass.sock");
    let listener = Listener::bind(&socket)?;
    Ok((listener, socket.into_os_string()))
}

/// Loopback only: nothing outside this machine can connect, and no firewall asks.
#[cfg(not(unix))]
fn bind() -> io::Result<(Listener, OsString)> {
    let listener = Listener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    Ok((listener, addr.to_string().into()))
}

/// 128 unguessable bits as hex. `RandomState` keys SipHash from the operating system's
/// random source, so its hashes serve without another dependency.
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let state = std::collections::hash_map::RandomState::new();
    (0u8..2)
        .map(|i| {
            let mut hasher = state.build_hasher();
            hasher.write_u8(i);
            format!("{:016x}", hasher.finish())
        })
        .collect()
}

/// Compares without stopping at the first difference, so timing tells nothing about the token.
fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn serve(mut stream: Stream, token: &str, on_request: &impl Fn(Request)) -> io::Result<()> {
    // A client that never finishes its prompt must not block the next one forever.
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut request = Vec::new();
    (&mut stream).take(MAX_REQUEST).read_to_end(&mut request)?;
    let request = String::from_utf8_lossy(&request);
    let Some((sent, prompt)) = request.split_once('\n') else {
        return Ok(());
    };
    if !same_token(sent, token) {
        return Ok(());
    }
    let (reply, answer) = mpsc::channel();
    on_request(Request {
        prompt: prompt.to_owned(),
        reply,
    });
    match answer.recv().ok().flatten() {
        Some(answer) => {
            stream.write_all(&[ANSWER])?;
            stream.write_all(answer.as_bytes())
        }
        None => Ok(()),
    }
}

/// What a git or ssh prompt asks for.
#[derive(Debug, PartialEq)]
pub enum Prompt {
    /// git's "Username for 'https://host'"; its password prompt follows right after.
    Username { host: String },
    /// git's "Password for 'https://user@host'".
    Password { host: String, user: Option<String> },
    /// ssh's "Are you sure you want to continue connecting (yes/no/[fingerprint])?".
    TrustHost { text: String },
    /// Anything else, e.g. an SSH key passphrase.
    Other { text: String, secret: bool },
}

impl Prompt {
    pub fn parse(prompt: &str) -> Prompt {
        let text = prompt.trim().trim_end_matches(':').trim().to_owned();
        let url = prompt
            .split('\'')
            .nth(1)
            .and_then(|u| u.split_once("://").map(|(_, rest)| rest));
        if let Some(rest) = url {
            let authority = rest.split('/').next().unwrap_or(rest);
            let (user, host) = match authority.rsplit_once('@') {
                Some((user, host)) => (Some(user.to_owned()), host.to_owned()),
                None => (None, authority.to_owned()),
            };
            if prompt.starts_with("Username for ") {
                return Prompt::Username { host };
            }
            if prompt.starts_with("Password for ") {
                return Prompt::Password { host, user };
            }
        }
        if prompt.contains("(yes/no") {
            return Prompt::TrustHost { text };
        }
        let lower = prompt.to_lowercase();
        let secret = ["pass", "token", "pin", "secret"]
            .iter()
            .any(|w| lower.contains(w));
        Prompt::Other { text, secret }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_and_ssh_prompts() {
        assert_eq!(
            Prompt::parse("Username for 'https://github.com': "),
            Prompt::Username {
                host: "github.com".into()
            }
        );
        assert_eq!(
            Prompt::parse("Password for 'https://me@git.example.org:8443': "),
            Prompt::Password {
                host: "git.example.org:8443".into(),
                user: Some("me".into())
            }
        );
        assert!(matches!(
            Prompt::parse("Are you sure you want to continue connecting (yes/no/[fingerprint])? "),
            Prompt::TrustHost { .. }
        ));
        assert_eq!(
            Prompt::parse("Enter passphrase for key '/home/me/.ssh/id_ed25519': "),
            Prompt::Other {
                text: "Enter passphrase for key '/home/me/.ssh/id_ed25519'".into(),
                secret: true
            }
        );
    }

    #[test]
    fn round_trip_answer_and_cancel() {
        let vars = listen(|req: Request| {
            let answer = match req.prompt.as_str() {
                "name?" => Some("octo".to_owned()),
                "empty?" => Some(String::new()),
                _ => None,
            };
            req.answer(answer);
        })
        .unwrap();
        let var = |name: &str| vars.iter().find(|(n, _)| *n == name).unwrap().1.clone();
        let (endpoint, token) = (var(SOCKET_ENV), var(TOKEN_ENV));
        let token = token.to_str().unwrap();
        assert_eq!(token.len(), 32);
        assert_eq!(ask(&endpoint, token, "name?").unwrap(), Some("octo".into()));
        assert_eq!(
            ask(&endpoint, token, "empty?").unwrap(),
            Some(String::new())
        );
        assert_eq!(ask(&endpoint, token, "cancel?").unwrap(), None);
        // Without the token the window never sees the prompt, and the helper gets no answer.
        assert_eq!(ask(&endpoint, "guess", "name?").unwrap(), None);
        #[cfg(unix)]
        let _ = std::fs::remove_dir_all(std::path::Path::new(&endpoint).parent().unwrap());
    }

    #[test]
    fn tokens_differ() {
        assert_ne!(new_token(), new_token());
    }
}
