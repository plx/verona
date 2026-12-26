//! Host credential add, metadata listing, and deletion (#164).

use std::{
    collections::BTreeSet,
    fmt,
    io::{self, IsTerminal, Read, Write},
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use verona_config::paths::StorageLayout;
use verona_credentials::{
    keychain::{Backend, CredentialName, CredentialStore, MAX_CREDENTIAL_BYTES},
    oauth::{OAuthAccount, OAuthClient, OAuthError},
};
use verona_types::secret::Secret;
use verona_types::{HttpEndpoint, endpoint::OAuthUrl, error::ErrorChain};

use crate::{args::EndpointParser, output::shown_after};

#[derive(Debug, Args)]
pub(crate) struct CredentialArgs {
    #[command(subcommand)]
    command: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Read a credential from standard input or a hidden terminal prompt.
    Add { name: CredentialName },
    /// Authorize a public OAuth client in the browser or by device code.
    Login(Box<LoginArgs>),
    /// Print stored credential names, one per line.
    List,
    /// Remove the credential with this name.
    Remove { name: CredentialName },
}

#[derive(Debug, Args)]
struct LoginArgs {
    /// Provider or service name.
    name: CredentialName,
    /// Public client identifier registered with the service.
    #[arg(long)]
    client_id: String,
    /// Token exchange and refresh endpoint.
    #[arg(long, allow_hyphen_values = true, value_parser = EndpointParser::<OAuthUrl>::new("an OAuth endpoint"))]
    token_url: HttpEndpoint<OAuthUrl>,
    /// Browser authorization endpoint, for a client supporting loopback redirects.
    #[arg(
        long,
        allow_hyphen_values = true,
        value_parser = EndpointParser::<OAuthUrl>::new("an OAuth endpoint"),
        conflicts_with = "device_url",
        required_unless_present = "device_url"
    )]
    authorization_url: Option<HttpEndpoint<OAuthUrl>>,
    /// Device authorization endpoint for a headless login.
    #[arg(long, allow_hyphen_values = true, value_parser = EndpointParser::<OAuthUrl>::new("an OAuth endpoint"))]
    device_url: Option<HttpEndpoint<OAuthUrl>>,
    /// Requested scope. Repeat for each scope.
    #[arg(long = "scope")]
    scopes: Vec<String>,
}

impl LoginArgs {
    fn authorize(&self, store: &CredentialStore, out: &mut impl Write) -> Result<()> {
        let mut client = OAuthClient::new(&self.client_id, self.token_url.clone())?;
        for scope in &self.scopes {
            client = client.with_scope(scope);
        }
        let account = OAuthAccount::new(store, self.name.clone());
        // `Presentation` has no cause, so keep it here.
        let mut unshown = None;
        let mut show = |instructions: fmt::Arguments<'_>| {
            writeln!(out, "{instructions}")
                .and_then(|()| out.flush())
                .map_err(|error| {
                    unshown = Some(error);
                    OAuthError::Presentation
                })
        };
        let signed_in = if let Some(endpoint) = &self.authorization_url {
            client.sign_in_browser(&account, endpoint.clone(), |url| {
                show(format_args!(
                    "Open this URL in your browser to authorize Verona.\n{url}"
                ))
            })
        } else if let Some(endpoint) = &self.device_url {
            client.sign_in_device(
                &account,
                endpoint.clone(),
                |url, code| {
                    show(format_args!(
                        "Open {url} in your browser and enter {}.",
                        code.escape_default()
                    ))
                },
                show_waiting,
            )
        } else {
            Ok(())
        };
        match (signed_in, unshown) {
            (Err(error), Some(cause)) => return Err(anyhow::Error::new(cause).context(error)),
            (signed_in, _) => signed_in?,
        }
        let shown = writeln!(out, "Authorized {}.", self.name);
        shown_after("saved the authorization", "the answer", shown)
    }
}

/// Tells the person who waits why no token can come at the moment (#1496).
fn show_waiting(failure: &OAuthError) {
    // The sign-in can still succeed if nobody reads standard error any more,
    // so a failed write is dropped. `eprintln!` would panic.
    let _ = writeln!(
        io::stderr(),
        "verona credentials: {}. Verona asks the --token-url endpoint again until the code expires.",
        ErrorChain::new(failure)
    );
}

pub(crate) fn run(args: &CredentialArgs, out: &mut impl Write) -> Result<()> {
    let store = CredentialStore::new(&StorageLayout::from_env()?);
    match &args.command {
        Action::Add { name } => {
            let raw = if io::stdin().is_terminal() {
                rpassword::prompt_password("Credential: ")?
            } else {
                let mut value = String::new();
                io::stdin()
                    .lock()
                    .take((MAX_CREDENTIAL_BYTES + 3) as u64)
                    .read_to_string(&mut value)?;
                if value.len() > MAX_CREDENTIAL_BYTES + 2 {
                    bail!("credential input is too large");
                }
                value
            };
            let backend = match store.add(name, &Secret::new(raw))? {
                Backend::Keychain => "OS keychain",
                Backend::PrivateFile => "private Linux credential file",
            };
            let shown = writeln!(out, "Saved {name} in the {backend}.");
            shown_after("saved the credential", "the answer", shown)?;
        }
        Action::Login(args) => args.authorize(&store, out)?,
        Action::List => {
            let mut names = BTreeSet::from_iter(store.list()?);
            names.extend(OAuthAccount::names(&store)?);
            for name in names {
                writeln!(out, "{name}")?;
            }
        }
        Action::Remove { name } => remove(&store, name, out)?,
    }
    Ok(())
}

/// Removes the stored key and the OAuth grant with this name. If only the key
/// could be removed, the error says that it is gone (#1507).
fn remove(store: &CredentialStore, name: &CredentialName, out: &mut impl Write) -> Result<()> {
    let key = store.remove(name)?;
    let grant = OAuthAccount::new(store, name.clone()).remove();
    let grant = if key {
        grant.context("removed the stored key, but could not remove the OAuth grant")?
    } else {
        grant?
    };
    if !key && !grant {
        bail!("credential was not found");
    }
    let shown = writeln!(out, "Removed {name}.");
    shown_after("removed the credential", "the answer", shown)
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    use super::*;
    use crate::args::{Cli, Command};

    /// An output whose reader ends once it has seen the instructions, which are
    /// the first text that the command flushes.
    #[derive(Default)]
    struct Instructions {
        text: Vec<u8>,
        ended: bool,
    }

    impl Write for Instructions {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.ended {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.text.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.ended = true;
            Ok(())
        }
    }

    #[test]
    fn remove_says_that_the_key_is_gone_if_the_grant_cannot_be_removed() {
        let home = tempfile::tempdir().unwrap();
        let layout = StorageLayout::under_home(home.path());
        let store = CredentialStore::simulated(&layout);
        let name: CredentialName = "fixture".parse().unwrap();
        store.add(&name, &Secret::new("synthetic-key")).unwrap();
        // A file in the place of the directory of the grants.
        std::fs::write(layout.data_dir().join("oauth"), "").unwrap();

        let mut out = Vec::new();
        let error = format!("{:#}", remove(&store, &name, &mut out).unwrap_err());
        let cause = "cannot access private credential storage: ";
        let gone = "removed the stored key, but could not remove the OAuth grant: ";
        assert!(error.starts_with(&format!("{gone}{cause}")), "{error}");
        assert!(!error.contains("synthetic-key"), "{error}");
        assert_eq!(store.list().unwrap(), []);

        // This time there was no key to remove, so the error names none.
        let error = format!("{:#}", remove(&store, &name, &mut out).unwrap_err());
        assert!(error.starts_with(cause), "{error}");
        assert_eq!(out, b"");
    }

    /// `verona credentials login` by device code against `server`.
    fn device_login(server: &MockServer) -> Box<LoginArgs> {
        let [device_url, token_url] =
            ["device", "token"].map(|at| format!("{}/{at}", server.uri()));
        let command = ["verona", "credentials", "login", "fixture"];
        let options = ["--client-id", "app", "--device-url", &device_url];
        let args = command.iter().chain(&options);
        let cli = Cli::try_parse_from(args.chain(&["--token-url", &token_url])).unwrap();
        let Command::Credentials(CredentialArgs {
            command: Action::Login(login),
        }) = cli.command
        else {
            panic!("expected a login");
        };
        login
    }

    /// The answer of the device endpoint.
    fn device(server: &MockServer) -> serde_json::Value {
        json!({
            "device_code": "synthetic-device", "user_code": "USER-123",
            "verification_uri": format!("{}/verify", server.uri()), "expires_in": 60,
        })
    }

    #[tokio::test]
    async fn login_says_why_it_cannot_show_the_instructions() {
        let server = MockServer::start().await;
        Mock::given(path("/device"))
            .respond_with(ResponseTemplate::new(200).set_body_json(device(&server)))
            .expect(1)
            .mount(&server)
            .await;
        let login = device_login(&server);
        let home = tempfile::tempdir().unwrap();
        let store = CredentialStore::simulated(&StorageLayout::under_home(home.path()));
        let (store, error) = tokio::task::spawn_blocking(move || {
            let mut out = Instructions {
                ended: true,
                ..Instructions::default()
            };
            let error = login.authorize(&store, &mut out).unwrap_err();
            (store, error)
        })
        .await
        .unwrap();
        let cause = io::Error::from(io::ErrorKind::BrokenPipe);
        assert_eq!(
            format!("{error:#}"),
            format!("could not present OAuth authorization instructions: {cause}")
        );
        assert_eq!(OAuthAccount::names(&store).unwrap(), Vec::new());
    }

    #[tokio::test]
    async fn login_says_that_it_saved_an_authorization_that_it_cannot_show() {
        let server = MockServer::start().await;
        let token = json!({"access_token": "synthetic-access", "token_type": "bearer"});
        for (at, body) in [("/device", device(&server)), ("/token", token)] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }
        let login = device_login(&server);

        let home = tempfile::tempdir().unwrap();
        let store = CredentialStore::simulated(&StorageLayout::under_home(home.path()));
        let (store, out, error) = tokio::task::spawn_blocking(move || {
            let mut out = Instructions::default();
            let error = login.authorize(&store, &mut out).unwrap_err();
            (store, out, error)
        })
        .await
        .unwrap();
        let text = String::from_utf8(out.text).unwrap();
        assert!(
            text.ends_with("in your browser and enter USER-123.\n"),
            "{text}"
        );
        let cause = io::Error::from(io::ErrorKind::BrokenPipe);
        assert_eq!(
            format!("{error:#}"),
            format!("saved the authorization, but could not show the answer: {cause}")
        );
        let saved = OAuthAccount::names(&store).unwrap();
        assert_eq!(saved, ["fixture".parse().unwrap()]);
    }
}
