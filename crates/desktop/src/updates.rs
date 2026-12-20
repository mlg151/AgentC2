use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Builder, Runtime, State, WebviewWindow};

#[cfg(feature = "signed-updater")]
use tauri_plugin_updater::{Update, UpdaterExt};

#[derive(Default)]
pub(super) struct DesktopUpdates {
    #[cfg(feature = "signed-updater")]
    cache: tokio::sync::Mutex<Cache>,
}

#[cfg(feature = "signed-updater")]
#[derive(Default)]
struct Cache {
    checked: bool,
    update: Option<Update>,
    package: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    State,
    Check,
    Download,
    Install,
}

#[derive(Serialize)]
pub(super) struct Status {
    phase: &'static str,
    installed: String,
    available: Option<String>,
}

#[cfg(feature = "signed-updater")]
const ENDPOINT: &str = "https://github.com/mlg151/AgentC2/releases/latest/download/latest.json";

#[cfg(feature = "signed-updater")]
fn enabled(config: &tauri::Config) -> bool {
    config.identifier == "com.agentc2.desktop"
        && config
            .plugins
            .0
            .get("updater")
            .and_then(|updater| updater["pubkey"].as_str())
            .is_some_and(|key| !key.trim().is_empty())
}

#[cfg(feature = "signed-updater")]
fn release_asset(url: &tauri::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("github.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().starts_with("/mlg151/AgentC2/releases/download/")
}

pub(super) fn configure<R: Runtime>(builder: Builder<R>, config: &tauri::Config) -> Builder<R> {
    #[cfg(feature = "signed-updater")]
    if enabled(config) {
        return builder.plugin(tauri_plugin_updater::Builder::new().build());
    }
    #[cfg(not(feature = "signed-updater"))]
    let _ = config;
    builder
}

#[tauri::command]
pub(super) async fn desktop_update<R: Runtime>(
    window: WebviewWindow<R>,
    app: AppHandle<R>,
    state: State<'_, DesktopUpdates>,
    action: Action,
) -> Result<Option<Status>, String> {
    if window.label() != "main" {
        return Err("Open AgentC2's main window to manage updates".into());
    }

    #[cfg(feature = "signed-updater")]
    if enabled(app.config()) {
        return active_update(&app, &state, action).await.map(Some);
    }

    let _ = (app, state);
    match action {
        Action::State => Ok(None),
        _ => Err("Updates are unavailable in this build".into()),
    }
}

#[cfg(feature = "signed-updater")]
async fn active_update<R: Runtime>(
    app: &AppHandle<R>,
    state: &DesktopUpdates,
    action: Action,
) -> Result<Status, String> {
    use std::time::Duration;

    let message = |error: tauri_plugin_updater::Error| {
        error.to_string().chars().take(500).collect::<String>()
    };
    let mut cache = state
        .cache
        .try_lock()
        .map_err(|_| "An update operation is already running")?;
    match action {
        Action::State => {}
        Action::Check if cache.package.is_none() => {
            let endpoint = ENDPOINT.parse().map_err(|_| "Invalid release feed URL")?;
            cache.update = None;
            cache.checked = false;
            let update = app
                .updater_builder()
                .endpoints(vec![endpoint])
                .map_err(message)?
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(message)?
                .check()
                .await
                .map_err(message)?;
            if update
                .as_ref()
                .is_some_and(|asset| !release_asset(&asset.download_url))
            {
                return Err("The update asset is outside the AgentC2 release repository".into());
            }
            cache.update = update;
            cache.checked = true;
        }
        Action::Check => {}
        Action::Download if cache.package.is_none() => {
            let update = cache
                .update
                .as_ref()
                .ok_or("Check for an update before downloading")?;
            cache.package = Some(update.download(|_, _| {}, || {}).await.map_err(message)?);
        }
        Action::Download => {}
        Action::Install => {
            let update = cache.update.clone().ok_or("No verified update is ready")?;
            let package = cache.package.take().ok_or("No verified update is ready")?;
            let result = tauri::async_runtime::spawn_blocking(move || {
                let result = update.install(&package);
                (package, result)
            })
            .await
            .map_err(|error| error.to_string())?;
            if let (package, Err(error)) = result {
                cache.package = Some(package);
                return Err(message(error));
            }
            app.request_restart();
        }
    }
    let phase = if matches!(action, Action::Install) {
        "installing"
    } else if cache.package.is_some() {
        "ready"
    } else if cache.update.is_some() {
        "available"
    } else if cache.checked {
        "current"
    } else {
        "idle"
    };
    Ok(Status {
        phase,
        installed: app.package_info().version.to_string(),
        available: cache.update.as_ref().map(|update| update.version.clone()),
    })
}

#[cfg(all(test, feature = "signed-updater"))]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_tagged_agentc2_release_assets() {
        assert!(release_asset(
            &"https://github.com/mlg151/AgentC2/releases/download/v0.5.1/AgentC2.AppImage"
                .parse()
                .unwrap()
        ));
        for value in [
            "http://github.com/mlg151/AgentC2/releases/download/v0.5.1/AgentC2.AppImage",
            "https://github.com/someone/AgentC2/releases/download/v0.5.1/AgentC2.AppImage",
            "https://github.com/mlg151/AgentC2/releases/latest/download/AgentC2.AppImage",
            "https://example.org/mlg151/AgentC2/releases/download/v0.5.1/AgentC2.AppImage",
        ] {
            assert!(!release_asset(&value.parse().unwrap()));
        }
    }

    #[test]
    fn configured_updates_require_a_signed_version_and_disable_downgrades() {
        let tauri: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater: tauri_plugin_updater::Config =
            serde_json::from_value(tauri["plugins"]["updater"].clone()).unwrap();
        assert!(updater.require_signed_version);
        assert!(!updater.allow_downgrades);
    }

    #[cfg(feature = "preview-test")]
    #[test]
    fn signed_package_must_match_its_bytes_and_announced_version() {
        use tauri::test;

        // The private test key was discarded after signing this fixture with the Tauri CLI.
        let key = include_str!("../tests/fixtures/updater/update.pub").trim();
        let signature = include_str!("../tests/fixtures/updater/update.sig").trim();
        let payload = b"AgentC2 updater signature fixture\n";
        let mut context = tauri::generate_context!();
        assert!(!enabled(context.config()));
        context.config_mut().plugins.0.get_mut("updater").unwrap()["pubkey"] = key.into();
        assert!(!enabled(context.config()));
        context.config_mut().identifier = "com.agentc2.desktop".into();
        assert!(enabled(context.config()));
        let app = configure(test::mock_builder(), context.config())
            .build(context)
            .unwrap();
        let updater = app
            .updater_builder()
            .target("linux-x86_64-appimage")
            .endpoints(vec![ENDPOINT.parse().unwrap()])
            .unwrap()
            .build()
            .unwrap();
        let manifest = |version| {
            serde_json::json!({
                "version": version,
                "platforms": {
                    "linux-x86_64-appimage": {
                        "url": "https://github.com/mlg151/AgentC2/releases/download/v999.0.0/AgentC2.AppImage",
                        "signature": signature,
                    }
                },
            })
        };
        let signed = updater
            .restore_update(manifest("999.0.0"))
            .unwrap()
            .unwrap();
        signed.verify(payload).unwrap();
        assert!(signed.verify(b"changed package").is_err());
        let wrong_version = updater
            .restore_update(manifest("999.0.1"))
            .unwrap()
            .unwrap();
        assert!(matches!(
            wrong_version.verify(payload),
            Err(tauri_plugin_updater::Error::SignedVersionMismatch { .. })
        ));
        assert!(updater.restore_update(manifest("0.0.0")).unwrap().is_none());
    }

    #[cfg(all(feature = "preview-test", target_os = "linux", target_arch = "x86_64"))]
    #[test]
    #[ignore = "requires a Docker-built signed AppImage and the published legacy AppImage"]
    fn installs_the_verified_appimage_into_a_disposable_copy() {
        use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};
        use tauri::test;

        let candidate = PathBuf::from(std::env::var_os("AGENTC2_SIGNED_APPIMAGE").unwrap());
        let directory = candidate.parent().unwrap();
        let signature = fs::read_to_string(candidate.with_extension("AppImage.sig")).unwrap();
        let key = fs::read_to_string(directory.join("REHEARSAL_UPDATER_KEY.pub")).unwrap();
        let previous = PathBuf::from(std::env::var_os("AGENTC2_LEGACY_APPIMAGE").unwrap());
        let version = std::env::var("AGENTC2_CANDIDATE_VERSION").unwrap();
        let work = tempfile::tempdir().unwrap();
        let installed = work.path().join("AgentC2.AppImage");
        fs::copy(&previous, &installed).unwrap();
        let original = fs::read(&installed).unwrap();
        let permissions = fs::metadata(&installed).unwrap().permissions().mode();

        let mut context = tauri::generate_context!();
        context.config_mut().identifier = "com.agentc2.desktop".into();
        context.config_mut().plugins.0.get_mut("updater").unwrap()["pubkey"] = key.trim().into();
        context.package_info_mut().version = "0.4.19".parse().unwrap();
        let app = configure(test::mock_builder(), context.config())
            .build(context)
            .unwrap();
        let updater = app
            .updater_builder()
            .target("linux-x86_64-appimage")
            .executable_path(&installed)
            .endpoints(vec![ENDPOINT.parse().unwrap()])
            .unwrap()
            .build()
            .unwrap();
        let signed = updater.restore_update(serde_json::json!({
            "version": version,
            "platforms": {
                "linux-x86_64-appimage": {
                    "url": format!("https://github.com/mlg151/AgentC2/releases/download/v{version}/AgentC2.AppImage"),
                    "signature": signature.trim(),
                }
            },
        })).unwrap().unwrap();
        assert!(signed.install(&original).is_err());
        assert!(fs::read(&installed).unwrap() == original);
        let update = fs::read(candidate).unwrap();
        signed.install(&update).unwrap();
        assert!(fs::read(&installed).unwrap() == update);
        assert_eq!(
            fs::metadata(&installed).unwrap().permissions().mode(),
            permissions
        );
    }
}
