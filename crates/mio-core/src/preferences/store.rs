use std::path::Path;

use anyhow::{Result, ensure};

use super::{
    io::{
        read_preferences_with_stamp, validate_encoded_budget, validate_loaded_preferences,
        validate_startup_config, validate_tls_certificates, validated_recent_project,
        write_preferences_with,
    },
    *,
};

impl StartupPreferences {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for UserPreferences {
    fn default() -> Self {
        // Safe MIO initial behavior; not evidence of External factory defaults.
        Self {
            version: VERSION,
            revision: 0,
            running: RunningAttackClose::Ask,
            finished: FinishedAttackClose::Ask,
            display: UserDisplaySettings::default(),
            message_editor: UserMessageEditorSettings::default(),
            misc: UserMiscSettings::default(),
            startup: StartupPreferences::default(),
            recent_projects: Vec::new(),
            custom_ca_ders: Vec::new(),
            preferred_ca_preset: None,
        }
    }
}

fn read_file_stamp(path: &Path) -> Option<PreferencesFileStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let modified = meta.modified().ok();
    #[cfg(unix)]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt as _;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let dev_ino = None;
    Some((meta.len(), modified, dev_ino))
}

impl PreferencesStore {
    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn is_isolated(&self) -> bool {
        self.path.is_none()
    }

    pub(crate) fn current(&self) -> &UserPreferencesState {
        &self.state
    }

    pub(crate) fn file_changed_on_disk(&self) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        let current = read_file_stamp(path);
        match (&self.file_stamp, &current) {
            (Some(prev), Some(now)) => prev != now,
            (None, Some(_)) => true,
            _ => false,
        }
    }

    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        let mut store = Self {
            path,
            state: UserPreferencesState {
                preferences: UserPreferences::default(),
                load_error: None,
            },
            file_stamp: None,
        };
        store.query();
        store
    }

    pub(crate) fn query(&mut self) -> UserPreferencesState {
        if let Some(path) = &self.path {
            match read_preferences_with_stamp(path) {
                Ok((preferences, stamp)) => {
                    self.state = UserPreferencesState {
                        preferences,
                        load_error: None,
                    };
                    self.file_stamp = stamp;
                }
                Err(error) => {
                    self.state = UserPreferencesState {
                        preferences: UserPreferences::default(),
                        load_error: Some(format!("用户偏好未载入，使用询问策略：{error:#}")),
                    };
                    self.file_stamp = read_file_stamp(path);
                }
            }
        }
        self.state.clone()
    }

    pub(crate) fn set(
        &mut self,
        expected: u64,
        running: RunningAttackClose,
        finished: FinishedAttackClose,
    ) -> Result<UserPreferences> {
        self.apply(|current| next_preferences(current, expected, running, finished))
    }

    pub(crate) fn set_workbench_settings(
        &mut self,
        expected: u64,
        display: UserDisplaySettings,
        message_editor: UserMessageEditorSettings,
        misc: UserMiscSettings,
    ) -> Result<UserPreferences> {
        display.validate()?;
        message_editor.validate()?;
        misc.validate()?;
        self.apply(|current| {
            ensure!(
                current.revision == expected,
                "用户偏好 revision 已改变；未覆盖，请重新读取后重试"
            );
            let revision = expected + 1;
            Ok(UserPreferences {
                version: VERSION,
                revision,
                display,
                message_editor,
                misc,
                ..current.clone()
            })
        })
    }

    pub(crate) fn set_startup(
        &mut self,
        expected: u64,
        default_config: StartupDefaultConfig,
        disable_extensions: bool,
    ) -> Result<UserPreferences> {
        self.apply(|current| {
            next_startup_preferences(current, expected, default_config, disable_extensions)
        })
    }

    pub(crate) fn set_tls_certificates(
        &mut self,
        expected: u64,
        certificates: Vec<Vec<u8>>,
    ) -> Result<UserPreferences> {
        validate_tls_certificates(&certificates)?;
        self.apply(|current| {
            ensure!(
                current.revision == expected,
                "用户偏好 revision 已改变；未覆盖，请重新读取后重试"
            );
            let revision = expected + 1;
            Ok(UserPreferences {
                revision,
                custom_ca_ders: certificates,
                ..current.clone()
            })
        })
    }

    pub(crate) fn set_preferred_ca_preset(
        &mut self,
        preset_id: Option<String>,
    ) -> Result<UserPreferences> {
        let normalized = preset_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if let Some(id) = &normalized {
            crate::ca_preset::resolve_ca_preset(id)?;
        }
        self.apply(|current| {
            if current.preferred_ca_preset == normalized {
                return Ok(current.clone());
            }
            Ok(UserPreferences {
                version: VERSION,
                revision: current.revision + 1,
                preferred_ca_preset: normalized,
                ..current.clone()
            })
        })
    }

    pub(crate) fn effective_upstream_tls(
        &self,
        project: &crate::UpstreamTlsSettings,
    ) -> Result<mio_proxy::UpstreamTls> {
        project.validate()?;
        if project.insecure_skip_verify || project.has_custom_root_override() {
            return Ok(project.to_proxy_tls());
        }
        ensure!(
            self.state.load_error.is_none(),
            "用户 TLS 设置未确认，未使用默认信任替代；请重新读取用户设置"
        );
        if self.state.preferences.custom_ca_ders.is_empty() {
            Ok(mio_proxy::UpstreamTls::System)
        } else {
            Ok(mio_proxy::UpstreamTls::CustomRoots {
                certificates_der: self.state.preferences.custom_ca_ders.clone(),
                include_system: true,
            })
        }
    }

    pub(crate) fn record_recent(
        &mut self,
        name: impl Into<String>,
        path: PathBuf,
        last_accessed_unix_ms: i64,
    ) -> Result<UserPreferences> {
        let name = name.into();
        self.apply(|current| next_recent_preferences(current, name, path, last_accessed_unix_ms))
    }

    pub(crate) fn remove_recent(
        &mut self,
        expected: u64,
        path: &Path,
    ) -> Result<UserPreferences> {
        let target = path.to_path_buf();
        self.apply(|current| next_removed_recent_preferences(current, expected, &target))
    }

    pub(crate) fn prune_missing_recent(&mut self, expected: u64) -> Result<UserPreferences> {
        self.apply(|current| next_pruned_recent_preferences(current, expected))
    }

    fn apply(
        &mut self,
        update: impl FnOnce(&UserPreferences) -> Result<UserPreferences>,
    ) -> Result<UserPreferences> {
        let (preferences, stamp) = if let Some(path) = &self.path {
            write_preferences_with(path, update)?
        } else {
            ensure!(
                self.state.load_error.is_none(),
                "用户偏好未载入；原文件未修改"
            );
            let preferences = update(&self.state.preferences)?;
            validate_loaded_preferences(&preferences)?;
            let encoded = serde_json::to_vec(&preferences)?;
            validate_encoded_budget(&preferences, encoded.len())?;
            (preferences, None)
        };
        self.state = UserPreferencesState {
            preferences: preferences.clone(),
            load_error: None,
        };
        if self.path.is_some() {
            self.file_stamp = stamp;
        }
        Ok(preferences)
    }
}

fn next_preferences(
    current: &UserPreferences,
    expected: u64,
    running: RunningAttackClose,
    finished: FinishedAttackClose,
) -> Result<UserPreferences> {
    ensure!(
        current.revision == expected,
        "用户偏好 revision 已改变；未覆盖，请重新读取后重试"
    );
    let revision = expected + 1;
    Ok(UserPreferences {
        version: VERSION,
        revision,
        running,
        finished,
        ..current.clone()
    })
}

fn next_startup_preferences(
    current: &UserPreferences,
    expected: u64,
    default_config: StartupDefaultConfig,
    disable_extensions: bool,
) -> Result<UserPreferences> {
    validate_startup_config(&default_config)?;
    ensure!(
        current.revision == expected,
        "用户偏好 revision 已改变；未覆盖，请重新读取后重试"
    );
    let revision = expected + 1;
    Ok(UserPreferences {
        version: VERSION,
        revision,
        startup: StartupPreferences {
            default_config: Some(default_config),
            disable_extensions,
        },
        ..current.clone()
    })
}

fn next_recent_preferences(
    current: &UserPreferences,
    name: String,
    path: PathBuf,
    last_accessed_unix_ms: i64,
) -> Result<UserPreferences> {
    let entry = validated_recent_project(name, path, last_accessed_unix_ms)?;
    let revision = current.revision + 1;
    let mut recent_projects =
        Vec::with_capacity((current.recent_projects.len() + 1).min(MAX_RECENT_PROJECTS));
    recent_projects.push(entry);
    for existing in &current.recent_projects {
        if existing.path != recent_projects[0].path {
            recent_projects.push(existing.clone());
        }
    }
    recent_projects.sort_by_key(|entry| std::cmp::Reverse(entry.last_accessed_unix_ms));
    recent_projects.truncate(MAX_RECENT_PROJECTS);
    Ok(UserPreferences {
        version: VERSION,
        revision,
        recent_projects,
        ..current.clone()
    })
}

fn next_removed_recent_preferences(
    current: &UserPreferences,
    expected: u64,
    path: &Path,
) -> Result<UserPreferences> {
    ensure!(
        current.revision == expected,
        "用户偏好 revision 已改变；未覆盖，请重新读取后重试"
    );
    let revision = expected + 1;
    let recent_projects = current
        .recent_projects
        .iter()
        .filter(|entry| entry.path != path)
        .cloned()
        .collect();
    Ok(UserPreferences {
        version: VERSION,
        revision,
        recent_projects,
        ..current.clone()
    })
}

fn next_pruned_recent_preferences(
    current: &UserPreferences,
    expected: u64,
) -> Result<UserPreferences> {
    ensure!(
        current.revision == expected,
        "用户偏好 revision 已改变；未覆盖，请重新读取后重试"
    );
    let revision = expected + 1;
    let recent_projects = current
        .recent_projects
        .iter()
        .filter(|entry| {
            !matches!(
                std::fs::metadata(&entry.path),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound
            )
        })
        .cloned()
        .collect();
    Ok(UserPreferences {
        version: VERSION,
        revision,
        recent_projects,
        ..current.clone()
    })
}
