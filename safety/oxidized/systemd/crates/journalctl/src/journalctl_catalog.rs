//! `src/journal/journalctl-catalog.c`

use sd_basic::env_util::secure_getenv;
use sd_basic::path_util::path_join;
use sd_basic::{Result, log_error_errno};
use sd_journal::catalog::{CATALOG_DATABASE, catalog_list, catalog_list_items, catalog_update};
use sd_shared::pager::pager_open;

use crate::journalctl::{Action, Args};

fn database(args: &Args) -> String {
    let database = secure_getenv("SYSTEMD_CATALOG");
    path_join(&[
        args.root.as_deref().unwrap_or(""),
        database.as_deref().unwrap_or(CATALOG_DATABASE),
    ])
}

pub fn action_update_catalog(args: &Args) -> Result {
    let sources = secure_getenv("SYSTEMD_CATALOG_SOURCES");
    let sources = sources.as_deref().map(|e| [e]);
    catalog_update(
        &database(args),
        args.root.as_deref(),
        sources.as_ref().map(|s| &s[..]),
    )
    .map_err(|e| log_error_errno!(e, "Failed to update catalog"))
}

pub fn action_list_catalog(args: &Args, items: &[String]) -> Result {
    let database = database(args);
    let oneline = args.action == Action::ListCatalog;

    pager_open(args.pager_flags);

    let mut out = sd_basic::stdio::stdout();
    if items.is_empty() {
        catalog_list(&mut out, &database, oneline)
    } else {
        catalog_list_items(&mut out, &database, oneline, items)
    }
    .map_err(|e| log_error_errno!(e, "Failed to list catalog"))
}
