//! What each subscription plan (cloud) and each edition (self-hosted) allows. One table each,
//! so a limit changes in one place.

use serde::Serialize;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Plan {
    Lite,
    Plus,
    Max,
}

impl Limits {
    /// These limits plus `units` purchased units of `kind`, held to the plan's cap.
    pub fn with_addon(mut self, plan: Plan, kind: &str, units: i64) -> Self {
        let extra = units
            .saturating_mul(addon_unit(kind).unwrap_or(0))
            .min(plan.addon_cap(kind));
        match kind {
            "agent" => self.agents += extra,
            "databases" => self.databases += extra,
            "destinations" => self.destinations += extra,
            "users" => self.users += extra,
            _ => {}
        }
        self
    }
}

#[derive(Serialize, Clone, Copy, Debug)]
pub struct Limits {
    pub agents: i64,
    pub databases: i64,
    pub destinations: i64,
    /// Extra destinations one backup entry can be copied to.
    pub replicas: i64,
    pub users: i64,
    pub engines: &'static [&'static str],
    /// Kinds of storage a destination may use.
    pub storage: &'static [&'static str],
    /// Engines that may have incremental backups and restore to a point in time.
    pub incremental: &'static [&'static str],
    /// Point-in-time recovery of PostgreSQL from its write-ahead log.
    pub pitr: bool,
    /// API tokens and the CLI.
    pub api: bool,
    /// Client workspaces and reports under one's own name.
    pub workspaces: bool,
    /// The shortest time between two runs of one schedule.
    pub min_interval_minutes: i64,
    /// The longest a backup may be kept by days or months; "keep all" is not limited.
    pub max_retention_days: i64,
    /// Grandfather-father-son rotation.
    pub gfs: bool,
    pub ssh_tunnel: bool,
    /// Telegram and Mattermost alerts.
    pub alerts: bool,
    /// Channels of a plan without `alerts` that may still tell the team a backup failed
    /// (e-mail, Slack or Telegram), so nobody pays just to learn their backups ran.
    pub failure_alerts: i64,
    /// Alerts by e-mail, on top of the chat services.
    pub email_alerts: bool,
    pub download_links: bool,
    /// How far back the audit log can be read.
    pub audit_days: i64,
    /// Download the audit log as a file.
    pub audit_export: bool,
}

const BASIC: &[&str] = &["postgresql", "mysql", "mariadb", "sqlite"];
const MORE: &[&str] = &[
    "postgresql",
    "mysql",
    "mariadb",
    "sqlite",
    "mongodb",
    "redis",
];
const ALL: &[&str] = &[
    "postgresql",
    "mysql",
    "mariadb",
    "sqlite",
    "mongodb",
    "redis",
    "elasticsearch",
    "opensearch",
];

/// Capacity sold on top of a plan: the kind and how much one purchased unit adds.
pub const ADDONS: [(&str, i64); 4] = [
    ("agent", 1),
    ("databases", 5),
    ("destinations", 5),
    ("users", 10),
];

/// What one unit of `kind` adds, or `None` for a kind that is not sold.
pub fn addon_unit(kind: &str) -> Option<i64> {
    ADDONS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, unit)| *unit)
}

impl Plan {
    /// The most extra capacity of `kind` a plan may hold. Plus stops short of Max, so a team that
    /// outgrows it has a reason to move up; Lite and Max sell none.
    pub fn addon_cap(self, kind: &str) -> i64 {
        match (self, kind) {
            (Plan::Plus, "agent") => 5,
            (Plan::Plus, "databases") => 35,
            (Plan::Plus, "destinations") => 10,
            (Plan::Plus, "users") => 30,
            _ => 0,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "lite" => Some(Plan::Lite),
            "plus" => Some(Plan::Plus),
            "max" => Some(Plan::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Plan::Lite => "lite",
            Plan::Plus => "plus",
            Plan::Max => "max",
        }
    }

    pub fn limits(self) -> Limits {
        match self {
            Plan::Lite => Limits {
                agents: 1,
                databases: 3,
                destinations: 2,
                replicas: 0,
                users: 2,
                engines: MORE,
                storage: &["s3"],
                incremental: &[],
                pitr: false,
                api: false,
                workspaces: false,
                min_interval_minutes: 24 * 60,
                max_retention_days: 30,
                gfs: false,
                ssh_tunnel: false,
                alerts: false,
                failure_alerts: 1,
                email_alerts: true,
                download_links: false,
                audit_days: 30,
                audit_export: false,
            },
            Plan::Plus => Limits {
                agents: 3,
                databases: 15,
                destinations: 5,
                replicas: 0,
                users: 10,
                engines: MORE,
                storage: &["s3", "sftp", "ftp", "smb"],
                incremental: &["mysql", "mariadb", "mongodb"],
                pitr: false,
                api: false,
                workspaces: false,
                min_interval_minutes: 60,
                max_retention_days: 365,
                gfs: false,
                ssh_tunnel: true,
                alerts: true,
                failure_alerts: 0,
                email_alerts: true,
                download_links: true,
                audit_days: 365,
                audit_export: false,
            },
            Plan::Max => Limits {
                agents: 20,
                databases: 100,
                destinations: 20,
                replicas: 2,
                users: 100,
                engines: ALL,
                storage: &["s3", "sftp", "ftp", "smb"],
                incremental: &["mysql", "mariadb", "mongodb", "postgresql"],
                pitr: true,
                api: true,
                workspaces: true,
                min_interval_minutes: 1,
                max_retention_days: 3650,
                gfs: true,
                ssh_tunnel: true,
                alerts: true,
                failure_alerts: 0,
                email_alerts: true,
                download_links: true,
                audit_days: 3 * 365,
                audit_export: true,
            },
        }
    }
}

/// A self-hosted installation's edition, opened by a license key. Security is never limited:
/// editions differ in engines, storage, advanced features and the number of users.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edition {
    Community,
    Starter,
    Enterprise,
}

/// No limit: the customer runs the hardware.
const ANY: i64 = i64::MAX;
const STORAGE: &[&str] = &["s3", "sftp", "ftp", "smb"];

impl Edition {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "community" => Some(Edition::Community),
            "starter" => Some(Edition::Starter),
            "enterprise" => Some(Edition::Enterprise),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Edition::Community => "community",
            Edition::Starter => "starter",
            Edition::Enterprise => "enterprise",
        }
    }

    /// More than one team (tenant) on one installation.
    pub fn multi_tenant(self) -> bool {
        self == Edition::Enterprise
    }

    pub fn limits(self) -> Limits {
        let community = Limits {
            agents: ANY,
            databases: ANY,
            destinations: ANY,
            replicas: 0,
            users: 3,
            engines: BASIC,
            storage: &["s3", "sftp"],
            incremental: &[],
            pitr: false,
            api: false,
            workspaces: false,
            min_interval_minutes: 1,
            max_retention_days: 3650,
            gfs: false,
            ssh_tunnel: false,
            alerts: true,
            failure_alerts: 0,
            email_alerts: false,
            download_links: false,
            audit_days: 3650,
            audit_export: false,
        };
        match self {
            Edition::Community => community,
            Edition::Starter => Limits {
                users: 25,
                engines: MORE,
                storage: STORAGE,
                incremental: &["mysql", "mariadb", "mongodb"],
                pitr: false,
                api: false,
                workspaces: false,
                ssh_tunnel: true,
                email_alerts: true,
                download_links: true,
                ..community
            },
            Edition::Enterprise => Limits {
                replicas: 2,
                users: ANY,
                engines: ALL,
                storage: STORAGE,
                incremental: &["mysql", "mariadb", "mongodb", "postgresql"],
                pitr: true,
                api: true,
                workspaces: true,
                gfs: true,
                ssh_tunnel: true,
                email_alerts: true,
                download_links: true,
                audit_export: true,
                ..community
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::ENGINES;

    #[test]
    fn plans_only_grow_and_name_real_engines() {
        let [lite, plus, max] = [Plan::Lite, Plan::Plus, Plan::Max].map(Plan::limits);
        for (small, big) in [(lite, plus), (plus, max)] {
            assert!(small.agents < big.agents && small.databases < big.databases);
            assert!(small.min_interval_minutes >= big.min_interval_minutes);
            assert!(small.max_retention_days <= big.max_retention_days);
            assert!(small.audit_days <= big.audit_days);
            assert!(!small.audit_export || big.audit_export);
            assert!(!small.email_alerts || big.email_alerts);
            assert!(small.engines.iter().all(|e| big.engines.contains(e)));
            assert!(
                small
                    .incremental
                    .iter()
                    .all(|e| big.incremental.contains(e))
            );
        }
        assert_eq!(max.engines.len(), ENGINES.len());
        assert!(max.engines.iter().all(|e| ENGINES.contains(e)));
        // Add-ons stay under Max, and only Plus sells them.
        for (kind, unit) in ADDONS {
            assert!(Plan::Plus.addon_cap(kind) > 0 && Plan::Plus.addon_cap(kind) % unit == 0);
            assert_eq!(Plan::Lite.addon_cap(kind) + Plan::Max.addon_cap(kind), 0);
        }
        let grown = plus.with_addon(Plan::Plus, "databases", 100);
        assert_eq!(grown.databases, plus.databases + 35);
        assert!(grown.databases < max.databases);
        assert_eq!(
            plus.with_addon(Plan::Plus, "agent", 2).agents,
            plus.agents + 2
        );
        assert_eq!(lite.with_addon(Plan::Lite, "agent", 2).agents, lite.agents);
        assert_eq!(Plan::parse("plus").map(Plan::as_str), Some("plus"));
        assert!(Plan::parse("gold").is_none());
    }

    #[test]
    fn editions_only_grow_and_name_real_engines() {
        let [community, starter, enterprise] =
            [Edition::Community, Edition::Starter, Edition::Enterprise].map(Edition::limits);
        for (small, big) in [(community, starter), (starter, enterprise)] {
            assert!(small.users < big.users);
            assert!(small.engines.iter().all(|e| big.engines.contains(e)));
            assert!(small.storage.iter().all(|e| big.storage.contains(e)));
            assert!(
                small
                    .incremental
                    .iter()
                    .all(|e| big.incremental.contains(e))
            );
            assert!(!small.gfs || big.gfs);
            assert!(!small.audit_export || big.audit_export);
        }
        assert!(!community.engines.contains(&"mongodb"));
        assert!(starter.engines.contains(&"redis") && !starter.engines.contains(&"opensearch"));
        assert_eq!(enterprise.engines.len(), ENGINES.len());
        assert!(ENGINES.iter().all(|e| enterprise.engines.contains(e)));
        assert!(Edition::Enterprise.multi_tenant() && !Edition::Starter.multi_tenant());
        for e in [Edition::Community, Edition::Starter, Edition::Enterprise] {
            assert_eq!(Edition::parse(e.as_str()), Some(e));
        }
        assert_eq!(Edition::parse("gold"), None);
    }
}
