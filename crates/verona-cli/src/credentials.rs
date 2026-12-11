//! Host credential add, metadata listing, and deletion (#164).

use std::io::{self, IsTerminal, Read, Write};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use verona_config::paths::StorageLayout;
use verona_credentials::{
    keychain::{Backend, CredentialStore, MAX_CREDENTIAL_BYTES},
    secret::ApiKey,
};

#[derive(Debug, Args)]
pub(crate) struct CredentialArgs {
    #[command(subcommand)]
    command: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Read a credential from standard input or a hidden terminal prompt.
    Add { name: String },
    /// Print stored credential names, one per line.
    List,
    /// Remove the credential with this name.
    Remove { name: String },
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
            let backend = match store.add(name, &ApiKey::new(raw))? {
                Backend::Keychain => "OS keychain",
                Backend::PrivateFile => "private Linux credential file",
            };
            writeln!(out, "Saved {name} in the {backend}.")?;
        }
        Action::List => {
            for name in store.list()? {
                writeln!(out, "{name}")?;
            }
        }
        Action::Remove { name } => {
            if !store.remove(name)? {
                bail!("credential was not found");
            }
            writeln!(out, "Removed {name}.")?;
        }
    }
    Ok(())
}
