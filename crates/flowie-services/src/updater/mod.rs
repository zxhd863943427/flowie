//! Automatic desktop application updates: manifest fetching, SHA-256 verification,
//! platform-safe replacement, and relaunch coordination.

#[cfg(not(target_family = "wasm"))]
#[path = "desktop.rs"]
mod imp;
#[cfg(target_family = "wasm")]
#[path = "web.rs"]
mod imp;

use std::cmp::Ordering;
#[cfg(not(target_family = "wasm"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc;
#[cfg(not(target_family = "wasm"))]
use std::sync::Arc;
use std::time::Duration;

use flowie_ui::config::ConfigStore;
use flowie_ui::platform::Os;
#[cfg(not(target_family = "wasm"))]
use flowie_ui::platform::{self, UpdateKind};
use gpui::{App, Context, Entity, EventEmitter, Task};
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateAsset {
    pub name: String,
    pub url: String,
    pub github_url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateHistoryEntry {
    pub version: String,
    pub date: String,
    pub prerelease: bool,
    pub notes_en: String,
    pub notes_zh: String,
}

impl UpdateHistoryEntry {
    pub fn localized_notes(&self, locale: &str) -> &str {
        if locale == "zh-CN" && !self.notes_zh.trim().is_empty() {
            &self.notes_zh
        } else {
            &self.notes_en
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRelease {
    pub version: String,
    pub tag: String,
    pub date: String,
    pub prerelease: bool,
    pub url: String,
    pub notes_en: String,
    pub notes_zh: String,
    pub history: Vec<UpdateHistoryEntry>,
    pub asset: Option<UpdateAsset>,
}

impl UpdateRelease {
    pub fn localized_notes(&self, locale: &str) -> &str {
        if locale == "zh-CN" && !self.notes_zh.trim().is_empty() {
            &self.notes_zh
        } else {
            &self.notes_en
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate { checked_manually: bool },
    Available { release: UpdateRelease, manual: bool },
    Downloading { release: UpdateRelease, downloaded: u64, total: Option<u64> },
    Installing { release: UpdateRelease },
    Failed { message: String, release: Option<UpdateRelease> },
}

#[derive(Clone, Debug)]
pub enum UpdateEvent {
    StateChanged,
    PromptAvailable(UpdateRelease),
    ReadyToRelaunch,
}

#[derive(Deserialize)]
struct ManifestAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    github_url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size: u64,
}

impl From<ManifestAsset> for UpdateAsset {
    fn from(a: ManifestAsset) -> Self {
        Self { name: a.name, url: a.url, github_url: a.github_url, sha256: a.sha256, size: a.size }
    }
}

#[derive(Deserialize, Default)]
struct ManifestAssets {
    macos: Option<ManifestAsset>,
    windows_x64: Option<ManifestAsset>,
    linux_appimage: Option<ManifestAsset>,
    linux_tar_gz: Option<ManifestAsset>,
}

#[derive(Deserialize, Default)]
struct ManifestNotes {
    #[serde(default)]
    en: String,
    #[serde(rename = "zh-CN", default)]
    zh_cn: String,
}

#[derive(Deserialize, Default)]
struct RawHistoryEntry {
    #[serde(default)]
    version: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    notes: ManifestNotes,
}

#[derive(Deserialize)]
struct RawManifest {
    version: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    url: String,
    #[serde(default)]
    notes: ManifestNotes,
    #[serde(default)]
    history: Vec<RawHistoryEntry>,
    #[serde(default)]
    assets: ManifestAssets,
}

/// SemVer ordering matching `whats_new` (major.minor.patch, then prerelease identifiers).
pub fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    fn parse(v: &str) -> Option<([u64; 3], Option<Vec<String>>)> {
        let v = v.trim().trim_start_matches('v');
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, Some(p.split('.').map(String::from).collect())),
            None => (v, None),
        };
        let mut nums = core.split('.').map(|n| n.parse::<u64>().ok());
        let out = [nums.next()??, nums.next()??, nums.next()??];
        Some((out, pre))
    }
    let (a, b) = (parse(a)?, parse(b)?);
    Some(a.0.cmp(&b.0).then_with(|| match (&a.1, &b.1) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            for (p, q) in x.iter().zip(y) {
                let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                    (Ok(m), Ok(n)) => m.cmp(&n),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => p.cmp(q),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
    }))
}

#[derive(Deserialize)]
struct AppStoreLookupResponse {
    #[serde(default)]
    results: Vec<AppStoreLookupEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppStoreLookupEntry {
    #[serde(default)]
    version: String,
    #[serde(default)]
    release_notes: String,
    #[serde(default)]
    current_version_release_date: String,
    #[serde(default)]
    track_view_url: String,
}

pub fn parse_app_store_lookup_json(raw: &str, running_version: &str) -> Result<Option<UpdateRelease>, String> {
    let parsed: AppStoreLookupResponse = serde_json::from_str(raw).map_err(|e| format!("invalid App Store lookup response: {e}"))?;
    let Some(entry) = parsed.results.into_iter().next() else {
        return Ok(None);
    };
    let version = entry.version.trim().trim_start_matches('v').to_string();
    if version.is_empty() || compare_semver(&version, running_version) != Some(Ordering::Greater) {
        return Ok(None);
    }
    let tag = format!("v{version}");
    let date = entry.current_version_release_date.get(..10).unwrap_or(entry.current_version_release_date.as_str()).to_string();
    let url = if entry.track_view_url.is_empty() { "https://apps.apple.com/app/id6835913837".to_string() } else { entry.track_view_url };
    Ok(Some(UpdateRelease {
        version,
        tag,
        date,
        prerelease: false,
        url,
        notes_en: entry.release_notes.clone(),
        notes_zh: entry.release_notes,
        history: Vec::new(),
        asset: None,
    }))
}

pub fn parse_manifest_json(
    raw: &str,
    running_version: &str,
    include_prereleases: bool,
    os: Os,
    is_appimage: bool,
) -> Result<Option<UpdateRelease>, String> {
    let manifest: RawManifest = serde_json::from_str(raw).map_err(|e| format!("invalid update manifest: {e}"))?;
    let is_pre = manifest.prerelease || manifest.version.contains('-');
    if !include_prereleases && is_pre {
        return Ok(None);
    }
    if compare_semver(&manifest.version, running_version) != Some(Ordering::Greater) {
        return Ok(None);
    }

    let picked = match os {
        Os::Mac => manifest.assets.macos,
        Os::Windows => manifest.assets.windows_x64,
        Os::Linux => {
            if is_appimage {
                manifest.assets.linux_appimage.or(manifest.assets.linux_tar_gz)
            } else {
                manifest.assets.linux_tar_gz.or(manifest.assets.linux_appimage)
            }
        }
        Os::Web => None,
    }
    .map(UpdateAsset::from)
    .filter(|a| !a.url.is_empty() || !a.github_url.is_empty());

    let tag = if manifest.tag.is_empty() { format!("v{}", manifest.version.trim_start_matches('v')) } else { manifest.tag };
    let url = if manifest.url.is_empty() { format!("https://flowie.org/changelog/#{tag}") } else { manifest.url };

    let target_version = manifest.version.clone();
    let mut history: Vec<UpdateHistoryEntry> = manifest
        .history
        .into_iter()
        .filter_map(|h| {
            let v = h.version.trim().trim_start_matches('v').to_string();
            let h_pre = h.prerelease || v.contains('-');
            if !include_prereleases && h_pre {
                return None;
            }
            if compare_semver(&v, running_version) != Some(Ordering::Greater) {
                return None;
            }
            if compare_semver(&v, &target_version) == Some(Ordering::Greater) {
                return None;
            }
            if h.notes.en.trim().is_empty() && h.notes.zh_cn.trim().is_empty() {
                return None;
            }
            Some(UpdateHistoryEntry { version: v, date: h.date, prerelease: h_pre, notes_en: h.notes.en, notes_zh: h.notes.zh_cn })
        })
        .collect();
    history.sort_by(|a, b| compare_semver(&b.version, &a.version).unwrap_or(Ordering::Equal));

    Ok(Some(UpdateRelease {
        version: target_version,
        tag,
        date: manifest.date,
        prerelease: is_pre,
        url,
        notes_en: manifest.notes.en,
        notes_zh: manifest.notes.zh_cn,
        history,
        asset: picked,
    }))
}

pub struct UpdateService {
    pub state: UpdateState,
    config: Entity<ConfigStore>,
    generation: u64,
    banner_dismissed: bool,
    task: Option<Task<()>>,
}

impl EventEmitter<UpdateEvent> for UpdateService {}

impl UpdateService {
    pub fn new(config: Entity<ConfigStore>) -> Self {
        Self { state: UpdateState::Idle, config, generation: 0, banner_dismissed: false, task: None }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.state, UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Installing { .. })
    }

    pub fn available_release(&self) -> Option<&UpdateRelease> {
        match &self.state {
            UpdateState::Available { release, .. } | UpdateState::Downloading { release, .. } | UpdateState::Installing { release } => {
                Some(release)
            }
            UpdateState::Failed { release, .. } => release.as_ref(),
            _ => None,
        }
    }

    pub fn banner_release(&self, cx: &App) -> Option<&UpdateRelease> {
        if self.banner_dismissed {
            return None;
        }
        let skipped = &self.config.read(cx).config().skipped_update_version;
        match &self.state {
            UpdateState::Available { release, .. } if release.version != *skipped => Some(release),
            UpdateState::Downloading { release, .. } | UpdateState::Installing { release } => Some(release),
            UpdateState::Failed { release: Some(release), .. } => Some(release),
            _ => None,
        }
    }

    pub fn dismiss_banner(&mut self, cx: &mut Context<Self>) {
        self.banner_dismissed = true;
        cx.emit(UpdateEvent::StateChanged);
        cx.notify();
    }

    pub fn skip_version(&mut self, version: String, cx: &mut Context<Self>) {
        self.config.update(cx, |store, cx| {
            store.update(cx, |c| c.skipped_update_version = version);
        });
        self.banner_dismissed = true;
        cx.emit(UpdateEvent::StateChanged);
        cx.notify();
    }

    pub fn check(&mut self, manual: bool, running_version: &'static str, cx: &mut Context<Self>) {
        if matches!(self.state, UpdateState::Downloading { .. } | UpdateState::Installing { .. }) {
            return;
        }
        if !manual && matches!(self.state, UpdateState::Checking) {
            return;
        }
        let cfg = self.config.read(cx).config();
        let include_prereleases = cfg.update_prereleases;
        let skipped = cfg.skipped_update_version.clone();
        #[cfg(not(target_family = "wasm"))]
        let update_kind = platform::host(cx).capabilities().update_kind;
        #[cfg(not(target_family = "wasm"))]
        let locale = flowie_ui::i18n::active();

        self.generation += 1;
        let gen = self.generation;
        if manual {
            self.banner_dismissed = false;
        }
        self.state = UpdateState::Checking;
        cx.emit(UpdateEvent::StateChanged);
        cx.notify();

        let (tx, rx) = mpsc::channel::<Result<Option<UpdateRelease>, String>>();
        #[cfg(not(target_family = "wasm"))]
        std::thread::spawn(move || {
            let res = imp::fetch_latest_release(running_version, include_prereleases, update_kind, locale);
            let _ = tx.send(res);
        });
        #[cfg(target_family = "wasm")]
        {
            let http = cx.http_client();
            let running = running_version.to_string();
            wasm_bindgen_futures::spawn_local(async move {
                let res = imp::fetch_latest_release(http, running, include_prereleases).await;
                let _ = tx.send(res);
            });
        }

        self.task = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(80)).await;
            match rx.try_recv() {
                Ok(res) => {
                    let _ = this.update(cx, |svc, cx| {
                        if svc.generation != gen {
                            return;
                        }
                        svc.task = None;
                        match res {
                            Ok(Some(release)) => {
                                let should_prompt = manual || release.version != skipped;
                                if should_prompt {
                                    svc.banner_dismissed = false;
                                }
                                svc.state = UpdateState::Available { release: release.clone(), manual };
                                cx.emit(UpdateEvent::StateChanged);
                                if should_prompt {
                                    cx.emit(UpdateEvent::PromptAvailable(release));
                                }
                            }
                            Ok(None) => {
                                svc.state = UpdateState::UpToDate { checked_manually: manual };
                                cx.emit(UpdateEvent::StateChanged);
                            }
                            Err(err) => {
                                if manual {
                                    svc.state = UpdateState::Failed { message: err, release: None };
                                } else {
                                    svc.state = UpdateState::Idle;
                                }
                                cx.emit(UpdateEvent::StateChanged);
                            }
                        }
                        cx.notify();
                    });
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }));
    }

    #[cfg(target_family = "wasm")]
    pub fn start_install(&mut self, release: UpdateRelease, cx: &mut Context<Self>) {
        if let Err(err) = imp::apply_web_update() {
            self.state = UpdateState::Failed { message: err, release: Some(release) };
            cx.emit(UpdateEvent::StateChanged);
            cx.notify();
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn start_install(&mut self, release: UpdateRelease, cx: &mut Context<Self>) {
        if platform::host(cx).capabilities().update_kind == UpdateKind::AppStore {
            let url = if release.url.is_empty() { platform::APP_STORE_URL } else { &release.url };
            platform::host(cx).open_url(url, cx);
            return;
        }
        if matches!(self.state, UpdateState::Downloading { .. } | UpdateState::Installing { .. }) {
            return;
        }
        self.generation += 1;
        let gen = self.generation;
        self.banner_dismissed = false;
        let total = release.asset.as_ref().and_then(|a| (a.size > 0).then_some(a.size));
        self.state = UpdateState::Downloading { release: release.clone(), downloaded: 0, total };
        cx.emit(UpdateEvent::StateChanged);
        cx.notify();

        let progress = Arc::new(AtomicU64::new(0));
        let total_atomic = Arc::new(AtomicU64::new(total.unwrap_or(0)));
        let installing_flag = Arc::new(AtomicBool::new(false));

        let prog_bg = Arc::clone(&progress);
        let total_bg = Arc::clone(&total_atomic);
        let inst_bg = Arc::clone(&installing_flag);
        let rel_bg = release.clone();
        let (tx, rx) = mpsc::channel::<Result<(), String>>();

        std::thread::spawn(move || {
            let res = imp::download_and_install(&rel_bg, &prog_bg, &total_bg, &inst_bg);
            let _ = tx.send(res);
        });

        self.task = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(100)).await;
            match rx.try_recv() {
                Ok(res) => {
                    let _ = this.update(cx, |svc, cx| {
                        if svc.generation != gen {
                            return;
                        }
                        svc.task = None;
                        match res {
                            Ok(()) => {
                                cx.emit(UpdateEvent::ReadyToRelaunch);
                            }
                            Err(err) => {
                                svc.state = UpdateState::Failed { message: err, release: Some(release.clone()) };
                                cx.emit(UpdateEvent::StateChanged);
                            }
                        }
                        cx.notify();
                    });
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    let dl = progress.load(AtomicOrdering::Relaxed);
                    let tot = total_atomic.load(AtomicOrdering::Relaxed);
                    let inst = installing_flag.load(AtomicOrdering::Relaxed);
                    let keep = this
                        .update(cx, |svc, cx| {
                            if svc.generation != gen {
                                return false;
                            }
                            svc.state = if inst {
                                UpdateState::Installing { release: release.clone() }
                            } else {
                                UpdateState::Downloading { release: release.clone(), downloaded: dl, total: (tot > 0).then_some(tot) }
                            };
                            cx.emit(UpdateEvent::StateChanged);
                            cx.notify();
                            true
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_rc_and_final() {
        assert_eq!(compare_semver("1.2.3", "1.2.2"), Some(Ordering::Greater));
        assert_eq!(compare_semver("v1.2.3", "1.2.3"), Some(Ordering::Equal));
        assert_eq!(compare_semver("1.2.3", "1.2.3-rc.2"), Some(Ordering::Greater));
        assert_eq!(compare_semver("1.2.3-rc.2", "1.2.3-rc.1"), Some(Ordering::Greater));
        assert_eq!(compare_semver("1.2.3-rc.10", "1.2.3-rc.2"), Some(Ordering::Greater));
    }

    #[test]
    fn manifest_filters_prereleases_and_selects_platform_asset() {
        let raw = r####"{
            "version": "1.3.0-rc.1",
            "tag": "v1.3.0-rc.1",
            "date": "2026-12-10",
            "prerelease": true,
            "url": "https://flowie.org/changelog/#v1.3.0-rc.1",
            "notes": { "en": "### Added\n- Fast", "zh-CN": "### 新增\n- 更快" },
            "assets": {
                "macos": { "name": "Flowie-1.3.0-rc.1-macos.zip", "url": "https://media.flowie.org/a.zip", "sha256": "abc", "size": 100 },
                "windows_x64": { "name": "Flowie-1.3.0-rc.1-windows-x64.zip", "url": "https://media.flowie.org/w.zip", "sha256": "def", "size": 200 },
                "linux_appimage": { "name": "Flowie-1.3.0-rc.1-linux-x86_64.AppImage", "url": "https://media.flowie.org/l.AppImage", "sha256": "ghi", "size": 300 },
                "linux_tar_gz": { "name": "Flowie-1.3.0-rc.1-linux-x86_64.tar.gz", "url": "https://media.flowie.org/l.tar.gz", "sha256": "jkl", "size": 400 }
            }
        }"####;

        assert_eq!(parse_manifest_json(raw, "1.2.2", false, Os::Mac, false).unwrap(), None);

        let mac = parse_manifest_json(raw, "1.2.2", true, Os::Mac, false).unwrap().unwrap();
        assert_eq!(mac.version, "1.3.0-rc.1");
        assert_eq!(mac.localized_notes("zh-CN"), "### 新增\n- 更快");
        assert_eq!(mac.localized_notes("en"), "### Added\n- Fast");
        assert_eq!(mac.asset.as_ref().unwrap().name, "Flowie-1.3.0-rc.1-macos.zip");

        let appimage = parse_manifest_json(raw, "1.2.2", true, Os::Linux, true).unwrap().unwrap();
        assert_eq!(appimage.asset.as_ref().unwrap().name, "Flowie-1.3.0-rc.1-linux-x86_64.AppImage");

        let targz = parse_manifest_json(raw, "1.2.2", true, Os::Linux, false).unwrap().unwrap();
        assert_eq!(targz.asset.as_ref().unwrap().name, "Flowie-1.3.0-rc.1-linux-x86_64.tar.gz");

        assert_eq!(parse_manifest_json(raw, "1.3.0", true, Os::Mac, false).unwrap(), None);
    }

    #[test]
    fn app_store_lookup_parses_store_version_and_notes() {
        let raw = r####"{
            "resultCount": 1,
            "results": [{
                "version": "1.3.0",
                "releaseNotes": "• Added sync speedups\n• Fixed layout",
                "currentVersionReleaseDate": "2026-12-10T08:00:00Z",
                "trackViewUrl": "https://apps.apple.com/cn/app/id6835913837"
            }]
        }"####;
        assert_eq!(parse_app_store_lookup_json(raw, "1.3.0").unwrap(), None);
        let rel = parse_app_store_lookup_json(raw, "1.2.2").unwrap().unwrap();
        assert_eq!(rel.version, "1.3.0");
        assert_eq!(rel.date, "2026-12-10");
        assert_eq!(rel.url, "https://apps.apple.com/cn/app/id6835913837");
        assert!(rel.localized_notes("zh-CN").contains("Added sync speedups"));
        assert!(rel.history.is_empty());
        assert!(rel.asset.is_none());
    }

    #[test]
    fn multi_version_history_filters_to_versions_above_running() {
        let raw = r####"{
            "version": "1.3.0",
            "date": "2026-12-10",
            "notes": { "en": "### Added\n- Latest", "zh-CN": "### 新增\n- 最新" },
            "history": [
                { "version": "1.3.0", "date": "2026-12-10", "notes": { "en": "### Added\n- Latest" } },
                { "version": "1.2.3", "date": "2026-12-09", "notes": { "en": "### Fixed\n- Middle" } },
                { "version": "1.2.3-rc.1", "date": "2026-12-08", "prerelease": true, "notes": { "en": "### Added\n- RC" } },
                { "version": "1.2.2", "date": "2026-12-07", "notes": { "en": "### Fixed\n- Current" } },
                { "version": "1.2.1", "date": "2026-12-06", "notes": { "en": "### Fixed\n- Older" } }
            ],
            "assets": {}
        }"####;
        let rel = parse_manifest_json(raw, "1.2.2", false, Os::Mac, false).unwrap().unwrap();
        let versions: Vec<&str> = rel.history.iter().map(|h| h.version.as_str()).collect();
        assert_eq!(versions, vec!["1.3.0", "1.2.3"]);
    }
}
