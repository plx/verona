//! Host credential add, metadata listing, and deletion (#164).

use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Read, Write},
};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use verona_config::paths::StorageLayout;
use verona_credentials::{
    keychain::{Backend, CredentialName, CredentialStore, MAX_CREDENTIAL_BYTES},
    oauth::{OAuthAccount, OAuthClient, OAuthError},
};
use verona_types::secret::Secret;
use verona_types::{HttpEndpoint, endpoint::OAuthUrl, error::ErrorChain};

use crate::args::EndpointParser;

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
        if let Some(endpoint) = &self.authorization_url {
            client.sign_in_browser(&account, endpoint.clone(), |url| {
                writeln!(
                    out,
                    "Open this URL in your browser to authorize Verona.\n{url}"
                )
                .and_then(|()| out.flush())
                .map_err(|_| OAuthError::Presentation)
            })?;
        } else if let Some(endpoint) = &self.device_url {
            client.sign_in_device(
                &account,
                endpoint.clone(),
                |url, code| {
                    writeln!(
                        out,
                        "Open {url} in your browser and enter {}.",
                        code.escape_default()
                    )
                    .and_then(|()| out.flush())
                    .map_err(|_| OAuthError::Presentation)
                },
                show_waiting,
            )?;
        }
        writeln!(out, "Authorized {}.", self.name)?;
        Ok(())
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
            writeln!(out, "Saved {name} in the {backend}.")?;
        }
        Action::Login(args) => args.authorize(&store, out)?,
        Action::List => {
            let mut names = BTreeSet::from_iter(store.list()?);
            names.extend(OAuthAccount::names(&store)?);
            for name in names {
                writeln!(out, "{name}")?;
            }
        }
        Action::Remove { name } => {
            let key = store.remove(name)?;
            let oauth = OAuthAccount::new(&store, name.clone()).remove()?;
            if !key && !oauth {
                bail!("credential was not found");
            }
            writeln!(out, "Removed {name}.")?;
        }
    }
    Ok(())
}
