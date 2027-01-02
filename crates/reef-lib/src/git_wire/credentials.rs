//! Credential helpers, run as git runs them: each `credential.helper` in
//! turn through the shell with `get`, until both a username and a password
//! are known, then `store` or `erase` to all of them. A secret reaches a
//! helper on its standard input only, never its arguments.

use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};

use gix::credentials::helper::{Action, NextAction};
use gix::credentials::protocol::{Context, ContextOptions, Outcome};

use super::Failure;
use super::settings::{self, Env};

/// The most a helper may answer.
const MOST_ANSWERED: u64 = 64 << 10;

/// The helpers of one URL, and why they gave no credentials.
pub(super) struct Helpers<'a> {
    settings: settings::Credentials,
    /// The username and password the remote's URL names, when they are for
    /// this URL: no helper is asked for them, and all are told of them.
    own: Option<(String, String)>,
    askpass: Option<&'static str>,
    env: Env<'a>,
    url: String,
    /// The passwords and tokens seen, for no error to repeat.
    pub(super) secrets: Vec<String>,
    /// Why the last request for credentials got none.
    pub(super) failure: Option<Failure>,
}

impl<'a> Helpers<'a> {
    /// The helpers `settings` names for `url`; `askpass` is the setting that
    /// would have git ask a program when they give nothing.
    pub(super) fn new(
        settings: settings::Credentials,
        own: Option<(String, String)>,
        askpass: Option<&'static str>,
        env: Env<'a>,
        url: &str,
    ) -> Helpers<'a> {
        Helpers {
            settings,
            own,
            askpass,
            env,
            url: url.to_owned(),
            secrets: Vec::new(),
            failure: None,
        }
    }

    /// Answers gitoxide's request for credentials, or for their keeping.
    /// `sent` is whether the server that last refused was sent them.
    pub(super) fn act(&mut self, action: Action, sent: bool) -> gix::Result<Option<Outcome>> {
        match action {
            Action::Get(context) => match self.fill(context) {
                Ok(outcome) => Ok(Some(outcome)),
                Err(failure) => {
                    self.failure = Some(failure);
                    Err(refused())
                }
            },
            Action::Store(payload) => {
                self.tell("store", &payload);
                Ok(None)
            }
            Action::Erase(payload) => {
                self.failure = Some(Failure::git(format!(
                    "fatal: Authentication failed for '{}'",
                    self.url
                )));
                // Only a password a server saw and refused is erased.
                if sent {
                    self.tell("erase", &payload);
                }
                Ok(None)
            }
        }
    }

    /// git's `credential fill`.
    fn fill(&mut self, mut context: Context) -> Result<Outcome, Failure> {
        context
            .destructure_url_in_place(self.settings.use_http_path)
            .map_err(|_| self.cannot_read("Username"))?;
        context.url = None;
        if let Some((username, password)) = self.own.clone() {
            (context.username, context.password) = (Some(username), Some(password));
        }
        if context.username.is_none() {
            context.username.clone_from(&self.settings.username);
        }
        for helper in self.settings.helpers.clone() {
            if context.username.is_some() && context.password.is_some() {
                break;
            }
            let command = self.command(&helper)?;
            // A newline in the URL or a username would let it name another
            // host's credential.
            let mut input = Vec::new();
            context.write_to(&mut input).map_err(|_| {
                Failure::git(format!(
                    "fatal: credential value for '{}' contains a newline",
                    self.url
                ))
            })?;
            let answer = run(&command, "get", &input)
                .and_then(|answer| Context::from_bytes(&answer, ContextOptions::default()).ok());
            let Some(answer) = answer else {
                continue;
            };
            if answer.quit == Some(true) {
                break;
            }
            context.username = answer.username.or(context.username);
            context.password = answer.password.or(context.password);
            context.oauth_refresh_token =
                answer.oauth_refresh_token.or(context.oauth_refresh_token);
            context.password_expiry_utc =
                answer.password_expiry_utc.or(context.password_expiry_utc);
            if context
                .password_expiry_utc
                .is_some_and(|at| at < jiff::Timestamp::now().as_second())
            {
                (context.password, context.password_expiry_utc) = (None, None);
            }
        }
        let (Some(username), Some(password)) = (context.username.clone(), context.password.clone())
        else {
            if let Some(setting) = self.askpass {
                return Err(Failure::Setting(setting.to_owned()));
            }
            return Err(self.cannot_read(if context.username.is_none() {
                "Username"
            } else {
                "Password"
            }));
        };
        self.secrets.push(password.clone());
        self.secrets
            .extend(context.oauth_refresh_token.iter().cloned());
        context.www_authenticate.clear();
        // Refused above for every value a helper answered; a URL with no
        // helper at all has not been looked at.
        context.write_to(std::io::sink()).map_err(|_| {
            Failure::git(format!(
                "fatal: credential value for '{}' contains a newline",
                self.url
            ))
        })?;
        Ok(Outcome {
            identity: gix::sec::identity::Account {
                username,
                password,
                oauth_refresh_token: context.oauth_refresh_token.clone(),
            },
            next: NextAction::from(context),
        })
    }

    /// git's words when no prompt is allowed.
    fn cannot_read(&self, what: &str) -> Failure {
        Failure::git(format!(
            "fatal: could not read {what} for '{}': terminal prompts disabled",
            self.url
        ))
    }

    fn tell(&self, operation: &str, payload: &[u8]) {
        for helper in &self.settings.helpers {
            if let Ok(command) = self.command(helper) {
                run(&command, operation, payload);
            }
        }
    }

    /// What the shell runs for `credential.helper = <helper>`. git would
    /// start a named one as `git credential-<name>`; without git, the
    /// program of that name on `PATH` is what it would have found.
    fn command(&self, helper: &str) -> Result<String, Failure> {
        if let Some(command) = helper.strip_prefix('!') {
            return Ok(command.to_owned());
        }
        if helper.starts_with('/') {
            return Ok(helper.to_owned());
        }
        let command = format!("git-credential-{helper}");
        let program = command.split_whitespace().next().unwrap_or_default();
        if super::on_path(program, self.env).is_none() {
            let name = program.trim_start_matches("git-credential-");
            return Err(Failure::Setting(format!("credential.helper={name}")));
        }
        Ok(command)
    }
}

/// The error gitoxide is given; [`Helpers::failure`] holds the real one.
fn refused() -> gix::Error {
    use gix::error::ErrorExt as _;
    std::io::Error::other("no credentials").raise()
}

/// Runs a helper's `operation` through the shell with `input`; its standard
/// output, unless it could not start or answered without end. git reads
/// what a failing helper wrote, so its status is not looked at. Its standard
/// error is dropped: it may hold the secret.
fn run(command: &str, operation: &str, input: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{command} {operation}"))
        .env_remove(super::ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        // A helper that reads nothing closes the pipe first.
        let _ = stdin.write_all(input).and_then(|()| stdin.write_all(b"\n"));
    }
    let mut answer = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take(MOST_ANSWERED + 1)
            .read_to_end(&mut answer)
            .ok()?;
    }
    let endless = answer.len() as u64 > MOST_ANSWERED;
    if endless {
        let _ = child.kill();
    }
    let _ = child.wait();
    (!endless).then_some(answer)
}
