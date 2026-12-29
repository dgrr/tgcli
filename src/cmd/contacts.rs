use crate::app::App;
use crate::cloud::{self, Source};
use crate::out;
use crate::store::{Contact, Store};
use crate::Cli;
use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum ContactsCommand {
    /// List all contacts
    List {
        /// Limit results
        #[arg(long)]
        limit: Option<i64>,
        /// Where to read (default: local)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
    /// Search contacts
    Search {
        /// Search query
        #[arg(long)]
        query: String,
        /// Limit results
        #[arg(long, default_value = "50")]
        limit: i64,
        /// Where to read (default: local)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
    /// Show a contact
    Show {
        /// User ID (as --user it also takes an @username or exact name)
        #[arg(long, visible_alias = "user")]
        id: i64,
        /// Where to read (default: local)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
}

pub async fn run(cli: &Cli, cmd: &ContactsCommand) -> Result<()> {
    let store = Store::open(&cli.store_dir()).await?;

    match cmd {
        ContactsCommand::List { limit, source } => {
            let contacts = match Source::pick(*source, false, "")? {
                Source::Local => store.list_contacts(*limit).await?,
                Source::Cloud => {
                    let app = cloud::connect(cli).await?;
                    let result = cloud::list_contacts(&app, None, *limit).await;
                    cache_and_close(app, &store, result).await?
                }
            };

            if cli.output.is_json() {
                out::write_json(&contacts)?;
            } else if cli.output.is_markdown() {
                cli.output.write_titled(&contacts, "Contacts")?;
            } else {
                cli.output.write(&contacts)?;
            }
        }
        ContactsCommand::Search {
            query,
            limit,
            source,
        } => {
            let contacts = match Source::pick(*source, false, "")? {
                Source::Local => store.search_contacts(query, *limit).await?,
                Source::Cloud => {
                    let app = cloud::connect(cli).await?;
                    let result = cloud::list_contacts(&app, Some(query), Some(*limit)).await;
                    cache_and_close(app, &store, result).await?
                }
            };

            if cli.output.is_json() {
                out::write_json(&contacts)?;
            } else if cli.output.is_markdown() {
                cli.output
                    .write_titled(&contacts, &format!("Contacts matching \"{}\"", query))?;
            } else {
                cli.output.write(&contacts)?;
            }
        }
        ContactsCommand::Show { id, source } => {
            let contact = match Source::pick(*source, false, "")? {
                Source::Local => store.get_contact(*id).await?,
                Source::Cloud => {
                    let app = cloud::connect(cli).await?;
                    let result = cloud::show_contact(&app, *id).await.map(|c| vec![c]);
                    cache_and_close(app, &store, result).await?.pop()
                }
            };
            match contact {
                Some(c) => {
                    cli.output.write(&c)?;
                }
                None => {
                    anyhow::bail!(
                        "Contact {} not found. Run `tgcli sync` to refresh your contacts.",
                        id
                    );
                }
            }
        }
    }
    Ok(())
}

/// Cache contacts read from Telegram and disconnect.
async fn cache_and_close(
    app: App,
    store: &Store,
    result: Result<Vec<Contact>>,
) -> Result<Vec<Contact>> {
    if let Ok(contacts) = &result {
        let entry = cloud::CacheEntry {
            contacts,
            ..Default::default()
        };
        cloud::cache(&app, store, entry).await;
    }
    cloud::close(app, result).await
}
