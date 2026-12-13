//! CLI helper utilities matching `roca-playground/internal/cli/helpers.go` byte-for-byte.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use crate::core::config::{ConfigFile, Paths};
use crate::provider;
use crate::reconcile;

pub fn or_dash(text: &str) -> &str {
    if text.is_empty() { "-" } else { text }
}

pub fn detected_agents_line(agents: &[String]) -> String {
    if agents.is_empty() {
        "none".to_string()
    } else {
        agents.join(", ")
    }
}

pub fn reconciliation_context_for(
    version: &str,
    paths: &Paths,
) -> Result<reconcile::ReconcileContext, String> {
    let file = ConfigFile::load(&paths.config)?;
    let mut retired = BTreeMap::new();
    let db_dir = Path::new(&paths.db).parent().unwrap_or(Path::new("."));
    retired.insert(
        "codex".to_string(),
        db_dir
            .join("credentials")
            .join("codex.json")
            .display()
            .to_string(),
    );
    Ok(reconcile::ReconcileContext {
        version: version.to_string(),
        config_path: paths.config.clone(),
        stamp_path: paths.reconciliation.clone(),
        file,
        env: Some(Arc::new(|k| std::env::var(k).unwrap_or_default())),
        look_path: Some(Arc::new(provider::look_path)),
        capabilities: HashMap::new(),
        retired_credential_paths: retired,
        recovery_backup_paths: Vec::new(),
    })
}
