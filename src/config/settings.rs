//! Setting names, types, defaults and input validation.

use super::Snapshot;
use crate::env::Backend;
use crate::util::expand;
use anyhow::{bail, Result};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueKind {
    Text,
    Path,
    Backend,
    Compression,
    RebuildMode,
    MountMode,
    Seconds,
    Days,
}

impl ValueKind {
    pub(crate) fn supports_auto(self) -> bool {
        matches!(self, Self::Backend | Self::Compression | Self::MountMode)
    }
}

pub(crate) struct Setting {
    pub key: &'static str,
    pub env: &'static str,
    pub kind: ValueKind,
    description: &'static str,
}

pub(crate) const KEYS: &[Setting] = &[
    Setting {
        key: "store",
        env: "CVENV_STORE",
        kind: ValueKind::Path,
        description: "default directory in which new envs are created",
    },
    Setting {
        key: "backend",
        env: "CVENV_BACKEND",
        kind: ValueKind::Backend,
        description: "image backend for builds: auto | apptainer | squashfuse",
    },
    Setting {
        key: "compression",
        env: "CVENV_COMPRESSION",
        kind: ValueKind::Compression,
        description: "compression of new images: auto (zstd where it can be read, else gzip) | zstd | lz4 | gzip",
    },
    Setting {
        key: "apptainer",
        env: "CVENV_APPTAINER",
        kind: ValueKind::Path,
        description: "apptainer (or singularity) executable",
    },
    Setting {
        key: "apptainer-conf",
        env: "CVENV_APPTAINER_CONF",
        kind: ValueKind::Path,
        description: "apptainer.conf (to detect site bind paths)",
    },
    Setting {
        key: "squashfuse",
        env: "CVENV_SQUASHFUSE",
        kind: ValueKind::Path,
        description: "squashfuse_ll (or squashfuse) executable",
    },
    Setting {
        key: "mount-timeout",
        env: "CVENV_MOUNT_TIMEOUT",
        kind: ValueKind::Seconds,
        description: "seconds an unused squashfuse mount stays",
    },
    Setting {
        key: "mount-mode",
        env: "CVENV_MOUNT_MODE",
        kind: ValueKind::MountMode,
        description: "squashfuse mounts: auto (private where possible, else shared) | private | systemd | direct",
    },
    Setting {
        key: "mount-root",
        env: "CVENV_MOUNT_ROOT",
        kind: ValueKind::Path,
        description: "where squashfuse images are mounted (default <store>/.cvenv-mnt)",
    },
    Setting {
        key: "mount-retention",
        env: "CVENV_MOUNT_RETENTION",
        kind: ValueKind::Days,
        description: "days before an old build's mount directory is removed",
    },
    Setting {
        key: "cache-retention",
        env: "CVENV_CACHE_RETENTION",
        kind: ValueKind::Days,
        description: "days before packages no build used leave the package cache",
    },
    Setting {
        key: "pixi",
        env: "CVENV_PIXI",
        kind: ValueKind::Path,
        description: "pixi executable (also copied into images)",
    },
    Setting {
        key: "build-tmpdir",
        env: "CVENV_BUILD_TMPDIR",
        kind: ValueKind::Path,
        description: "node-local scratch dir for builds",
    },
    Setting {
        key: "pixi-cache",
        env: "CVENV_PIXI_CACHE",
        kind: ValueKind::Path,
        description: "persistent package cache for builds",
    },
    Setting {
        key: "base-image",
        env: "CVENV_BASE_IMAGE",
        kind: ValueKind::Text,
        description: "default base image for Apptainer builds (default: the pinned pixi image)",
    },
    Setting {
        key: "build-apptainer-args",
        env: "CVENV_BUILD_APPTAINER_ARGS",
        kind: ValueKind::Text,
        description: "extra `apptainer build` arguments, e.g. --fakeroot (shell words)",
    },
    Setting {
        key: "rebuild-mode",
        env: "CVENV_REBUILD_MODE",
        kind: ValueKind::RebuildMode,
        description: "where `cvenv rebuild` builds: local | batch (as a batch job)",
    },
    Setting {
        key: "slurm-args",
        env: "CVENV_SLURM_ARGS",
        kind: ValueKind::Text,
        description: "sbatch arguments for batch builds on Slurm (`cvenv rebuild --batch`)",
    },
    Setting {
        key: "pbs-args",
        env: "CVENV_PBS_ARGS",
        kind: ValueKind::Text,
        description: "qsub arguments for batch builds on PBS (`cvenv rebuild --batch`)",
    },
    Setting {
        key: "shared-install",
        env: "CVENV_SHARED_INSTALL",
        kind: ValueKind::Path,
        description: "a directory others can read, for the cvenv copy that shared envs' shims run",
    },
    Setting {
        key: "repo",
        env: "CVENV_REPO",
        kind: ValueKind::Text,
        description: "GitHub repo that `cvenv self-update` installs releases from",
    },
];

pub(crate) fn setting(key: &str) -> Option<&'static Setting> {
    KEYS.iter().find(|s| s.key == key)
}

const DEFAULT_MOUNT_TIMEOUT: u64 = 600;
pub(crate) const DEFAULT_MOUNT_RETENTION_DAYS: u64 = 14;
pub(crate) const DEFAULT_CACHE_RETENTION_DAYS: u64 = 30;
const DEFAULT_TMP: &str = "/tmp";

pub(crate) fn mount_timeout() -> u64 {
    super::value("mount-timeout")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_MOUNT_TIMEOUT)
}

pub(crate) fn mount_retention() -> std::time::Duration {
    let days = super::value("mount-retention")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MOUNT_RETENTION_DAYS);
    std::time::Duration::from_secs(days.saturating_mul(86400))
}

pub(crate) fn build_tmpdir(cfg: &Snapshot) -> PathBuf {
    cfg.value("build-tmpdir")
        .map(|v| expand(&v))
        .unwrap_or_else(|| DEFAULT_TMP.into())
}

/// `rebuild-mode`: where `cvenv rebuild` builds without `--batch` or `--local`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RebuildMode {
    Local,
    Batch,
}

impl RebuildMode {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "local" => Some(Self::Local),
            "batch" => Some(Self::Batch),
            _ => None,
        }
    }
}

/// The `rebuild-mode` setting; None while unset.
pub(crate) fn rebuild_mode() -> Result<Option<RebuildMode>> {
    let Some(v) = super::value("rebuild-mode") else {
        return Ok(None);
    };
    match RebuildMode::parse(&v) {
        Some(m) => Ok(Some(m)),
        None => crate::bail_hint!(
            "`cvenv config set rebuild-mode batch` (or local)",
            "invalid `rebuild-mode` setting '{}' (local or batch)",
            v.trim()
        ),
    }
}

pub(crate) fn backend() -> Result<Option<Backend>> {
    let Some(v) = super::value("backend") else {
        return Ok(None);
    };
    match v.trim().to_lowercase().as_str() {
        "" | "auto" => Ok(None),
        other => Backend::parse(other).map(Some).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid `backend` setting '{}' (auto, apptainer or squashfuse)",
                other
            )
        }),
    }
}

/// `mount-mode`. Auto: a private namespace (privns.rs) where that works, else a shared
/// mount through systemd if the user's instance runs, else directly. Private: only private
/// namespaces. Systemd, Direct: only shared mounts, started that way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MountMode {
    Auto,
    Private,
    Systemd,
    Direct,
}

impl MountMode {
    fn parse(v: &str) -> Option<Self> {
        match v {
            "" | "auto" => Some(Self::Auto),
            "private" => Some(Self::Private),
            "systemd" => Some(Self::Systemd),
            "direct" => Some(Self::Direct),
            _ => None,
        }
    }
}

pub(crate) fn mount_mode() -> Result<MountMode> {
    mount_mode_in(&super::load_config())
}

pub(crate) fn mount_mode_in(cfg: &Snapshot) -> Result<MountMode> {
    let value = cfg
        .value("mount-mode")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    MountMode::parse(&value).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid `mount-mode` setting '{}' (auto, private, systemd or direct)",
            value
        )
    })
}

impl Setting {
    pub(crate) fn description(&self) -> String {
        let text = self.description;
        match self.key {
            "cache-retention" => {
                format!("{text} (default {DEFAULT_CACHE_RETENTION_DAYS}, 0: never)")
            }
            "mount-timeout" => format!("{text} (default {DEFAULT_MOUNT_TIMEOUT})"),
            "mount-retention" => format!("{text} (default {DEFAULT_MOUNT_RETENTION_DAYS})"),
            "build-tmpdir" => format!("{text} (default {DEFAULT_TMP})"),
            _ => text.into(),
        }
    }

    pub(crate) fn validate(&self, v: &str) -> Result<()> {
        let (key, kind) = (self.key, self.kind);
        let t = v.trim().to_lowercase();
        if t.is_empty() && kind != ValueKind::Text {
            crate::bail_hint!(
                format!("`cvenv config unset {}` clears it", key),
                "{} can't be empty",
                key
            );
        }
        if kind.supports_auto() && t == "auto" {
            return Ok(());
        }
        let expected = match kind {
            ValueKind::Backend if Backend::parse(&t).is_none() => "auto, apptainer or squashfuse",
            ValueKind::Compression if crate::compression::Compression::parse(&t).is_none() => {
                "auto, zstd, lz4 or gzip"
            }
            ValueKind::RebuildMode if RebuildMode::parse(&t).is_none() => "local or batch",
            ValueKind::MountMode if MountMode::parse(&t).is_none() => {
                "auto, private, systemd or direct"
            }
            ValueKind::Seconds | ValueKind::Days => {
                if t.parse::<u64>()
                    .is_ok_and(|n| kind == ValueKind::Seconds || n.checked_mul(86400).is_some())
                {
                    return Ok(());
                }
                "a whole number (0 or more)"
            }
            _ => return Ok(()),
        };
        bail!("invalid {} '{}': expected {}", key, v, expected)
    }

    /// What an unset key means here, and whether that was detected on this node (a tool found)
    /// rather than a fixed default.
    pub(crate) fn default_description(&self, cfg: &Snapshot) -> (String, bool) {
        match self.key {
            "store" => fixed(cfg.store_dir().display().to_string()),
            "mount-root" => fixed(crate::squash::mount_root_in(cfg).display().to_string()),
            "backend" => backend_default(cfg),
            "mount-mode" => mount_mode_default(cfg),
            "compression" => fixed(crate::compression::auto_summary(cfg)),
            "apptainer" => found(Backend::Apptainer.locate_tool_in(cfg)),
            "squashfuse" => found(Backend::Squashfuse.locate_tool_in(cfg)),
            "pixi" => found(crate::runtime::find_pixi_in(cfg).ok()),
            "apptainer-conf" => found(
                Backend::Apptainer
                    .locate_tool_in(cfg)
                    .and_then(|app| crate::runtime::apptainer_conf_in(&app, cfg)),
            ),
            "mount-timeout" => fixed(DEFAULT_MOUNT_TIMEOUT.to_string()),
            "mount-retention" => fixed(DEFAULT_MOUNT_RETENTION_DAYS.to_string()),
            "cache-retention" => fixed(DEFAULT_CACHE_RETENTION_DAYS.to_string()),
            "build-tmpdir" => fixed(DEFAULT_TMP.into()),
            "base-image" => fixed(crate::build::DEFAULT_BASE_IMAGE.into()),
            "rebuild-mode" => fixed("local".into()),
            "repo" => fixed(crate::update::DEFAULT_REPO.into()),
            _ => fixed("(none)".into()),
        }
    }
}

fn found(p: Option<PathBuf>) -> (String, bool) {
    match p {
        Some(p) => (p.display().to_string(), true),
        None => ("(not found)".into(), false),
    }
}

fn fixed(value: String) -> (String, bool) {
    (value, false)
}

fn backend_default(cfg: &Snapshot) -> (String, bool) {
    fixed(
        match (
            Backend::Apptainer.locate_tool_in(cfg),
            Backend::Squashfuse.locate_tool_in(cfg),
        ) {
            (Some(_), _) => "auto (new envs: apptainer on this node)".into(),
            (None, Some(_)) => "auto (new envs: squashfuse on this node)".into(),
            (None, None) => "auto (neither apptainer nor squashfuse found)".into(),
        },
    )
}

fn mount_mode_default(cfg: &Snapshot) -> (String, bool) {
    fixed({
        let shared = if crate::squash::mount::systemd_user_runtime().is_some() {
            "systemd"
        } else {
            "direct"
        };
        if crate::privns::known_unsupported_in(cfg) {
            format!(
                "auto ({} on this node: private mounts don't work here)",
                shared
            )
        } else {
            format!("auto (private on this node; {} where that fails)", shared)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_values_are_checked() {
        let validate = |key: &str, v: &str| setting(key).unwrap().validate(v);
        assert!(validate("backend", "auto").is_ok());
        assert!(validate("backend", "apptainer").is_ok());
        assert!(validate("backend", "Squashfuse").is_ok());
        assert!(validate("backend", "bogus").is_err());
        assert!(validate("rebuild-mode", "local").is_ok());
        assert!(validate("rebuild-mode", "Batch").is_ok());
        assert!(validate("rebuild-mode", "slurm").is_err());
        assert!(validate("mount-mode", "auto").is_ok());
        assert!(validate("mount-mode", "systemd").is_ok());
        assert!(validate("mount-mode", "direct").is_ok());
        assert!(validate("mount-mode", "private").is_ok());
        assert!(validate("mount-mode", "fuse").is_err());
        assert!(validate("mount-timeout", "0").is_ok());
        assert!(validate("mount-timeout", "-1").is_err());
        assert!(validate("mount-timeout", "abc").is_err());
        assert!(validate("mount-retention", "0").is_ok());
        assert!(validate("mount-retention", "14").is_ok());
        assert!(validate("mount-retention", "-1").is_err());
        assert!(validate("mount-retention", &u64::MAX.to_string()).is_err());
        assert!(validate("cache-retention", "0").is_ok());
        assert!(validate("cache-retention", "30").is_ok());
        assert!(validate("cache-retention", "a month").is_err());
        for k in [
            "store",
            "mount-root",
            "shared-install",
            "backend",
            "rebuild-mode",
            "mount-mode",
            "mount-timeout",
            "mount-retention",
        ] {
            assert!(validate(k, " ").is_err(), "{k}");
        }
        assert!(validate("slurm-args", "").is_ok());
    }
}
