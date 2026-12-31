//! A profile-local reference, never a new session kind or a Host preference.
use super::*;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs::File, path::Path};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Reserved,
    Published,
    NeedsReview,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    schema: u32,
    pub main_id: String,
    phase: Phase,
    greeting_version: u32,
    #[serde(rename = "display_name")]
    pub name: String,
    #[serde(rename = "avatar_seed")]
    pub seed: String,
    #[serde(rename = "avatar_generation")]
    pub generation: u64,
    pub preset: usize,
    pub motion: bool,
    // Kept for Host-side SOUL migration. Never write a synthetic legacy style.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    style: String,
}
impl Default for Identity {
    fn default() -> Self {
        Self {
            schema: 1,
            main_id: String::new(),
            phase: Phase::Reserved,
            greeting_version: 0,
            name: "Nous".into(),
            seed: "nous-0219".into(),
            generation: 0,
            preset: 0,
            motion: true,
            style: String::new(),
        }
    }
}

// Lock a stable inode, not a JSON file replaced by rename. Never hold the lock
// across UI callbacks, Host IO, or an await.
pub(super) fn lock(dir: &Path) -> Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("personal-identity.lock"))?;
    lock.lock()?;
    Ok(lock)
}
const FILE: &str = "personal-identity.json";

pub(super) fn desktop_prefs(dir: &Path) -> Result<Prefs> {
    let _guard = lock(dir)?;
    let path = dir.join("desktop.json");
    if !path.try_exists()? {
        return Ok(Prefs {
            language: "zh-CN".into(),
            right_open: true,
            auto_expand_work: true,
            personal_tab: super::activity_tab(),
            ..Default::default()
        });
    }
    ensure!(path.symlink_metadata()?.is_file(), "invalid desktop.json");
    Ok(serde_json::from_reader(File::open(path)?)?)
}

impl Identity {
    pub fn needs_review(&self) -> bool {
        self.phase == Phase::NeedsReview
    }
    pub(super) fn load(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(FILE);
        if !path.try_exists()? {
            return Ok(None);
        }
        let i: Self = serde_json::from_reader(File::open(path)?)?;
        i.validate()?;
        Ok(Some(i))
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == 1
                && !self.main_id.is_empty()
                && self.greeting_version <= 1
                && self.preset < 6
                && !self.name.trim().is_empty()
                && !self.seed.is_empty(),
            "invalid personal identity"
        );
        if self.phase == Phase::Reserved {
            ensure!(valid_key(&self.main_id), "invalid reservation")
        }
        Ok(())
    }
    fn save(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(dir.join(FILE))?;
        Ok(())
    }
    fn choose(data: &Snapshot) -> Self {
        // The Host only publishes the sole PA (possibly started by CLI).
        // Never turn an unbound legacy draft into the main conversation.
        if let Some(s) = data.sessions.iter().find(|s| s.personal) {
            Self {
                main_id: s.id.clone(),
                phase: Phase::Published,
                ..Self::default()
            }
        } else {
            Self {
                main_id: uuid::Uuid::new_v4().simple().to_string(),
                greeting_version: u32::from(data.sessions.is_empty()),
                ..Self::default()
            }
        }
    }
    fn observe(&mut self, data: &Snapshot) {
        let role = data
            .sessions
            .iter()
            .find(|s| s.id == self.main_id)
            .map(|s| s.personal);
        self.phase = match (self.phase, role) {
            (_, Some(true)) => Phase::Published,
            (Phase::Reserved, None) => Phase::Reserved,
            _ => Phase::NeedsReview,
        };
    }
    fn reconcile(
        dir: &Path,
        data: &Snapshot,
        drafts: &mut drafts::Drafts,
        host: &Host,
    ) -> Result<Self> {
        ensure!(
            !data.personal_path.is_empty() && host.ssh.is_empty() && !drafts.read_only,
            "local personal sessions unavailable"
        );
        let _guard = lock(dir)?;
        let old = Self::load(dir)?;
        let mut i = match old.as_ref() {
            Some(i) => i.clone(),
            None => Self::choose(data),
        };
        i.observe(data);
        if i.phase == Phase::Reserved
            && drafts
                .find(&i.main_id)
                .is_some_and(|d| !d.personal_on(host))
        {
            i.phase = Phase::NeedsReview;
        }
        // The reference is durable first: a crash here repairs the SAME draft.
        if old.as_ref() != Some(&i) {
            i.save(dir)?;
        }
        if i.phase == Phase::Reserved && drafts.find(&i.main_id).is_none() {
            drafts.reserve_locked(dir, host, data, &i.main_id)?;
        }
        Ok(i)
    }
}
fn valid_key(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Desk {
    pub fn sync_identity(&mut self) {
        let data = &self.machines[0].data;
        if data.personal_path.is_empty() || !self.machines[0].online {
            return;
        }
        // Do no filesystem work on streaming deltas.
        if !self.identity.main_id.is_empty() {
            let mut next = self.identity.clone();
            next.observe(data);
            if next.phase == self.identity.phase {
                return;
            }
        }
        match Identity::reconcile(&home(), data, &mut self.blanks, &self.hosts[0]) {
            Ok(i) => {
                if i.needs_review() {
                    self.error = tr("Global conversation unavailable").into();
                }
                self.identity = i;
            }
            Err(e) => self.error = format!("{}: {e}", tr("Could not load personal-identity.json")),
        }
    }
    pub fn edit_identity(&mut self, edit: impl FnOnce(&mut Identity)) -> bool {
        let result = (|| -> Result<Identity> {
            let dir = home();
            let _guard = lock(&dir)?;
            let mut i = Identity::load(&dir)?.ok_or_else(|| anyhow::anyhow!("missing identity"))?;
            let binding = i.main_id.clone();
            edit(&mut i);
            ensure!(binding == i.main_id, "The global conversation is permanent");
            i.save(&dir)?;
            Ok(i)
        })();
        match result {
            Ok(i) => {
                self.identity = i;
                true
            }
            Err(e) => {
                self.error = format!("{}: {e}", tr("Could not save preferences"));
                false
            }
        }
    }
    pub fn main_chat(&self) -> bool {
        self.personal() && self.identity.main_id == self.id
    }
    pub fn dismiss_guide(&mut self) {
        if self.welcome() {
            let id = self.id.clone();
            self.edit_identity(|i| {
                if i.main_id == id {
                    i.greeting_version = 0;
                }
            });
        }
        self.guide_open = false;
    }
    pub fn welcome(&self) -> bool {
        self.main_chat()
            && self.identity.phase == Phase::Reserved
            && self.identity.greeting_version == 1
            && self.blank().is_some_and(|d| d.sent.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::{FILE, Host, Identity, Path, Phase, Result, Session, Snapshot, drafts, valid_key};
    use drafts::Drafts;
    #[test]
    fn first_launch_starts_in_the_unified_view_with_activity() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = super::desktop_prefs(tmp.path())?;
        assert_eq!(p.language, "zh-CN");
        assert!(!p.disable_update_checks);
        assert!(p.right_open && !p.hide_sidebar);
        assert!(p.auto_expand_work);
        assert_eq!(p.personal_tab, super::activity_tab());
        assert_eq!(p.startup, super::Startup::Resume);
        Ok(())
    }
    #[test]
    fn public_updates_respect_existing_preferences() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for disabled in [true, false] {
            std::fs::write(
                tmp.path().join("desktop.json"),
                serde_json::to_vec(&serde_json::json!({"disable_update_checks":disabled}))?,
            )?;
            assert_eq!(
                super::desktop_prefs(tmp.path())?.disable_update_checks,
                disabled
            );
        }
        Ok(())
    }
    #[test]
    fn saved_desktop_choices_and_identity_survive_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut i = sync(dir, &["b"])?;
        i.style = "brief".into();
        i.save(dir)?;
        let mut p = super::desktop_prefs(dir)?;
        p.left_width = Some(260.);
        p.language = "ja".into();
        p.personal_tab = 2;
        p.auto_expand_work = false;
        std::fs::write(dir.join("desktop.json"), serde_json::to_vec(&p)?)?;
        let saved = super::desktop_prefs(dir)?;
        assert_eq!(saved.personal_tab, 2);
        assert_eq!(saved.language, "ja");
        assert_eq!(saved.left_width, Some(260.));
        assert!(!saved.auto_expand_work);
        let saved = sync(dir, &["b"])?;
        assert_eq!(saved.main_id, "b");
        assert_eq!(saved.style, "brief");
        Ok(())
    }
    fn snapshot(ids: &[&str]) -> Snapshot {
        Snapshot {
            personal_path: "/personal".into(),
            sessions: ids
                .iter()
                .enumerate()
                .map(|(ix, id)| Session {
                    id: (*id).into(),
                    personal: true,
                    updated: ix as i64,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }
    fn sync(dir: &Path, ids: &[&str]) -> Result<Identity> {
        Identity::reconcile(
            dir,
            &snapshot(ids),
            &mut Drafts::load(dir)?,
            &Host::default(),
        )
    }
    #[test]
    fn guide_skip_is_durable_and_does_not_create_another_draft() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut i = sync(dir, &[])?;
        assert_eq!(i.greeting_version, 1);
        let before = std::fs::read(dir.join("drafts.json"))?;
        i.greeting_version = 0;
        i.save(dir)?;
        let reloaded = sync(dir, &[])?;
        assert_eq!(reloaded.greeting_version, 0);
        assert_eq!(reloaded.main_id, i.main_id);
        assert_eq!(before, std::fs::read(dir.join("drafts.json"))?);
        let mut old = snapshot(&["old-project"]);
        old.sessions[0].personal = false;
        let chosen = Identity::choose(&old);
        assert_eq!(chosen.greeting_version, 0);
        Ok(())
    }
    #[test]
    fn adopts_cli_session_but_never_replaces_a_published_binding() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let i = sync(dir, &["cli"])?;
        assert_eq!(i.main_id, "cli");
        assert_eq!(i.phase, Phase::Published);
        assert!(!dir.join("drafts.json").exists());
        let next = sync(dir, &["other"])?;
        assert!(next.needs_review());
        assert_eq!(next.main_id, "cli");
        Ok(())
    }
    #[test]
    fn racing_windows_crash_repair_lost_ack_and_role_mismatch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let ids = std::thread::scope(|s| {
            let handles: Vec<_> = (0..5)
                .map(|_| s.spawn(|| sync(dir, &[]).unwrap().main_id))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        let id = &ids[0];
        assert!(valid_key(id));
        assert!(ids.iter().all(|other| other == id));
        assert_eq!(Drafts::load(dir)?.personal(&Host::default()).count(), 1);
        std::fs::remove_file(dir.join("drafts.json"))?;
        let mut i = sync(dir, &[])?;
        assert_eq!(&i.main_id, id);
        assert_eq!(i.greeting_version, 1);
        assert!(Drafts::load(dir)?.find(id).is_some());
        i.name = "Test".into();
        i.motion = false;
        i.save(dir)?;
        let i = sync(dir, &[id])?;
        assert_eq!(i.phase, Phase::Published);
        assert!(!i.motion);
        assert_eq!(i.name, "Test");
        let mut invalid = snapshot(&[id]);
        invalid.sessions[0].personal = false;
        assert!(
            Identity::reconcile(dir, &invalid, &mut Drafts::load(dir)?, &Host::default())?
                .needs_review()
        );
        assert!(sync(dir, &[])?.needs_review());
        Ok(())
    }
    #[test]
    fn offline_unknown_schema_or_broken_drafts_cannot_reserve() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        assert!(
            Identity::reconcile(
                dir,
                &Snapshot::default(),
                &mut Drafts::default(),
                &Host::default()
            )
            .is_err()
        );
        assert!(
            Identity::reconcile(
                dir,
                &snapshot(&[]),
                &mut Drafts::unreadable(),
                &Host::default()
            )
            .is_err()
        );
        assert!(!dir.join(FILE).exists());
        for bytes in ["{", r#"{"schema":99}"#] {
            std::fs::write(dir.join(FILE), bytes)?;
            assert!(sync(dir, &[]).is_err());
            assert_eq!(std::fs::read_to_string(dir.join(FILE))?, bytes);
            assert!(!dir.join("drafts.json").exists());
        }
        Ok(())
    }

    #[test]
    fn unbound_legacy_drafts_are_not_resumed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let old = "1".repeat(32);
        Drafts::default().reserve_locked(dir, &Host::default(), &snapshot(&[]), &old)?;
        let selected = sync(dir, &[])?;
        assert_ne!(selected.main_id, old);
        assert_eq!(selected.phase, Phase::Reserved);
        assert!(Drafts::load(dir)?.find(&selected.main_id).is_some());
        Ok(())
    }
}

// Modified for Nous.
