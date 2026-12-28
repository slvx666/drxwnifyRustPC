//! Android's vk_library_exclusions.xml. Deliberately separate from blocked_tracks:
//! taking a heart back must not make a public song unplayable in an album or search.
use crate::prefs::Prefs;
use crate::shared_prefs::{SharedPrefs, SpValue};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const FILE: &str = "vk_library_exclusions";
pub const COPIES: &str = "vk_saved_tracks";
pub const ONLY_SAVED: &str = "miniVkSavedOnly";
pub const SHOW_REMOVED: &str = "miniVkShowRemoved";
pub const PRIMARY: &str = "primaryMetadataSource";

/// Normalizes a raw VK id (`owner_audio` or `owner_audio_accessKey`) to `owner_audio`.
pub fn base_of_raw(raw: &str) -> Option<String> {
    let mut parts = raw.split('_');
    let owner = parts.next()?.parse::<i64>().ok().filter(|x| *x != 0)?;
    let audio = parts.next()?.parse::<i64>().ok().filter(|x| *x > 0)?;
    Some(format!("{owner}_{audio}"))
}

/// VK sometimes changes the access key between the catalog, a saved copy and a playlist.
/// That credential is neither part of the track's identity nor suitable for an exclusion file.
pub fn base(id: &str) -> Option<String> {
    base_of_raw(
        id.strip_prefix("mfb:")
            .unwrap_or(id)
            .strip_prefix("src:VK:")?,
    )
}

pub fn scope(prefs: &Prefs) -> String {
    let uid = prefs
        .get_str(crate::keys::vk::USER_ID)
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|x| *x > 0);
    format!(
        "v1:{}:",
        uid.map(|n| n.to_string()).unwrap_or_else(|| "local".into())
    )
}

/// Android writes VK@<user> for new likes. Legacy VK rows share the
/// account marker written when that phone first learned its user ID.
pub fn owner_tag(prefs: &Prefs) -> String {
    user_of(&scope(prefs)).map_or_else(|| "VK".to_owned(), |user| format!("VK@{user}"))
}

pub fn belongs_to(owners: &SharedPrefs, row: &str, tag: &str) -> bool {
    match owners.get_str(row) {
        None => true, // backups predating LikeOwners
        Some("VK") => owners
            .get_str("__vk_default_owner")
            .is_none_or(|s| s == tag),
        Some(s) => s == tag,
    }
}

fn user_of(scope: &str) -> Option<i64> {
    let id = scope
        .strip_prefix("v1:")?
        .strip_suffix(':')?
        .parse::<i64>()
        .ok()
        .filter(|x| *x > 0)?;
    (scope == format!("v1:{id}:")).then_some(id)
}

/// VK copy ownership, not the original uploader, determines which account a pair belongs to.
fn owned_copy(raw: &str, user_id: i64) -> Option<String> {
    if user_id <= 0 {
        return None;
    }
    let normalized = base_of_raw(raw)?;
    let owner = normalized.split_once('_')?.0.parse::<i64>().ok()?;
    (owner == user_id).then_some(normalized)
}

/// Returns canonical `owner_audio` copies owned by `user_id` stored in `saved`
/// (`vk_saved_tracks`) under any key whose `base_of_raw` matches `base_of_raw(key)`.
pub fn owned_copies(saved: &SharedPrefs, user_id: i64, key: &str) -> Vec<String> {
    if user_id <= 0 {
        return Vec::new();
    }
    let Some(target) = base_of_raw(key) else {
        return Vec::new();
    };
    let mut copies = BTreeSet::new();
    for (k, v) in &saved.values {
        let SpValue::String(val) = v else { continue };
        if base_of_raw(k).as_deref() != Some(target.as_str()) {
            continue;
        }
        if let Some(copy) = owned_copy(val, user_id) {
            copies.insert(copy);
        }
    }
    copies.into_iter().collect()
}

fn build_links(prefix: &str, saved: &SharedPrefs) -> BTreeMap<String, BTreeSet<String>> {
    let Some(user) = user_of(prefix) else {
        return BTreeMap::new();
    };
    let mut links: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (k, v) in &saved.values {
        let SpValue::String(val) = v else { continue };
        let Some(copy) = owned_copy(val, user) else {
            continue;
        };
        let Some(original) = base_of_raw(k) else {
            continue;
        };
        if original == copy {
            continue;
        }
        links
            .entry(original.clone())
            .or_default()
            .insert(copy.clone());
        links.entry(copy).or_default().insert(original);
    }
    links
}

fn counterparts_from(start: &str, links: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    let mut out = Vec::new();
    seen.insert(start.to_string());
    queue.push_back(start.to_string());
    while let Some(node) = queue.pop_front() {
        let Some(peers) = links.get(&node) else {
            continue;
        };
        for peer in peers {
            if seen.insert(peer.clone()) {
                out.push(peer.clone());
                queue.push_back(peer.clone());
            }
        }
    }
    out
}

/// Group a VK original and every saved copy owned by the active account.
/// Build once per list, never scan the mapping file for each song.
pub fn copy_groups(saved: &SharedPrefs, prefs: &Prefs) -> BTreeMap<String, String> {
    let links = build_links(&scope(prefs), saved);
    let mut groups = BTreeMap::new();
    for root in links.keys() {
        if groups.contains_key(root) {
            continue;
        }
        groups.insert(root.clone(), root.clone());
        for other in counterparts_from(root, &links) {
            groups.insert(other, root.clone());
        }
    }
    groups
}

pub fn group_key(id: &str, groups: &BTreeMap<String, String>) -> Option<String> {
    let raw = base(id)?;
    Some(groups.get(&raw).cloned().unwrap_or(raw))
}

/// Keep labels valid for Android's preferences XML, including an emoji at the length limit.
fn label(title: &str, base: &str) -> String {
    let text: String = title
        .trim()
        .chars()
        .filter(|&c| {
            let cp = c as u32;
            matches!(cp, 0x20..=0xd7ff | 0xe000..=0xfffd | 0x10000..=0x10ffff)
        })
        .take(240)
        .collect();
    if text.trim().is_empty() {
        let audio = base.split_once('_').map(|(_, a)| a).unwrap_or(base);
        format!("VK · {audio}")
    } else {
        text
    }
}

fn write_scope(p: &mut SharedPrefs, state: &Exclusions) {
    if state.prefix.is_empty() {
        return;
    }
    let prefix = state.prefix.as_str();
    p.values.retain(|k, v| {
        if !matches!(v, SpValue::String(_)) {
            return true;
        }
        let scoped = k.strip_prefix("alias:").unwrap_or(k.as_str());
        !scoped.starts_with(prefix)
    });
    for (k, v) in &state.entries {
        p.values.insert(k.clone(), SpValue::String(v.clone()));
    }
    for (alias, target) in &state.aliases {
        p.values
            .insert(format!("alias:{alias}"), SpValue::String(target.clone()));
    }
}

fn exclude_in(current: &mut Exclusions, id: &str, title: &str, saved: &SharedPrefs) -> bool {
    if current.prefix.is_empty() {
        return false;
    }
    let Some(base_id) = base(id) else {
        return false;
    };
    let links = build_links(&current.prefix, saved);
    let mut keys = vec![format!("{}{base_id}", current.prefix)];
    let mut key_set: BTreeSet<String> = keys.iter().cloned().collect();
    for peer in counterparts_from(&base_id, &links) {
        let scoped = format!("{}{peer}", current.prefix);
        if key_set.insert(scoped.clone()) {
            keys.push(scoped);
        }
    }
    // A mapping may have become known only after an earlier offline unlike.
    let mut existing = Vec::new();
    let mut existing_set = BTreeSet::new();
    for k in &keys {
        let found = current
            .aliases
            .get(k)
            .cloned()
            .or_else(|| current.entries.contains_key(k).then(|| k.clone()));
        if let Some(target) = found
            && existing_set.insert(target.clone())
        {
            existing.push(target);
        }
    }
    let canonical = existing.first().cloned().unwrap_or_else(|| keys[0].clone());
    if existing.len() == 1
        && keys
            .iter()
            .all(|k| k == &canonical || current.aliases.get(k) == Some(&canonical))
    {
        return false;
    }
    if existing.is_empty() {
        current
            .entries
            .insert(canonical.clone(), label(title, &base_id));
    } else {
        for old in &existing {
            if old != &canonical {
                current.entries.remove(old);
            }
        }
    }
    if existing.len() > 1 {
        for target in current.aliases.values_mut() {
            if existing_set.contains(target.as_str()) {
                *target = canonical.clone();
            }
        }
    }
    for alias in keys.into_iter().chain(existing) {
        if alias != canonical {
            current.aliases.insert(alias, canonical.clone());
        }
    }
    true
}

fn restore_group(current: &mut Exclusions, start_raw: &str, saved: &SharedPrefs) -> bool {
    let links = build_links(&current.prefix, saved);
    let mut targets = BTreeSet::new();
    let mut seen_bases = BTreeSet::new();
    let mut queue = VecDeque::new();
    seen_bases.insert(start_raw.to_string());
    queue.push_back(start_raw.to_string());
    while let Some(raw) = queue.pop_front() {
        let scoped = format!("{}{raw}", current.prefix);
        let target = current
            .aliases
            .get(&scoped)
            .cloned()
            .or_else(|| current.entries.contains_key(&scoped).then_some(scoped));
        if let Some(t) = target
            && targets.insert(t.clone())
        {
            if let Some(t_raw) = t.strip_prefix(&current.prefix)
                && seen_bases.insert(t_raw.to_string())
            {
                queue.push_back(t_raw.to_string());
            }
            for (alias, to) in &current.aliases {
                if to == &t
                    && let Some(a_raw) = alias.strip_prefix(&current.prefix)
                    && seen_bases.insert(a_raw.to_string())
                {
                    queue.push_back(a_raw.to_string());
                }
            }
        }
        if let Some(peers) = links.get(&raw) {
            for peer in peers {
                if seen_bases.insert(peer.clone()) {
                    queue.push_back(peer.clone());
                }
            }
        }
    }
    if targets.is_empty() {
        return false;
    }
    current.entries.retain(|k, _| !targets.contains(k.as_str()));
    current.aliases.retain(|_, v| !targets.contains(v.as_str()));
    true
}

#[derive(Default, Debug)]
pub struct Exclusions {
    prefix: String,
    entries: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
}

impl Exclusions {
    fn read_scope(p: &SharedPrefs, prefix: String) -> Self {
        let mut entries = BTreeMap::new();
        let mut aliases = BTreeMap::new();
        if !prefix.is_empty() {
            for (k, v) in &p.values {
                let SpValue::String(value) = v else { continue };
                let (is_alias, scoped) = match k.strip_prefix("alias:") {
                    Some(rest) => (true, rest),
                    None => (false, k.as_str()),
                };
                let Some(raw) = scoped.strip_prefix(&prefix) else {
                    continue;
                };
                if base_of_raw(raw).as_deref() != Some(raw) {
                    continue;
                }
                if is_alias {
                    aliases.insert(scoped.to_string(), value.clone());
                } else {
                    entries.insert(scoped.to_string(), value.clone());
                }
            }
            aliases.retain(|alias, target| {
                !entries.contains_key(alias.as_str()) && entries.contains_key(target.as_str())
            });
        }
        Self {
            prefix,
            entries,
            aliases,
        }
    }

    pub fn read(p: &SharedPrefs, prefs: &Prefs) -> Self {
        Self::read_scope(p, scope(prefs))
    }

    /// Older archives can learn about a copy after the original was hidden.
    /// These derived aliases are for lookup only. Do not write them to the XML.
    pub fn with_groups(mut self, groups: &BTreeMap<String, String>) -> Self {
        if self.entries.is_empty() || groups.is_empty() {
            return self;
        }
        let mut hidden = BTreeMap::new();
        for (alias, target) in self
            .aliases
            .iter()
            .chain(self.entries.keys().map(|k| (k, k)))
        {
            if let Some(raw) = alias.strip_prefix(&self.prefix)
                && let Some(group) = groups.get(raw)
            {
                hidden.entry(group).or_insert_with(|| target.clone());
            }
        }
        for (base, group) in groups {
            if let Some(target) = hidden.get(group) {
                let key = format!("{}{base}", self.prefix);
                if !self.entries.contains_key(&key) {
                    self.aliases.entry(key).or_insert_with(|| target.clone());
                }
            }
        }
        self
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &String)> {
        self.entries.iter()
    }
    pub fn count(&self) -> usize {
        self.entries.len()
    }
    fn key(&self, id: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let key = format!("{}{}", self.prefix, base(id)?);
        if let Some(target) = self.aliases.get(&key) {
            return self.entries.contains_key(target).then(|| target.clone());
        }
        self.entries.contains_key(&key).then_some(key)
    }
    pub fn contains(&self, id: &str) -> bool {
        self.key(id).is_some()
    }
    pub fn restore(&self, p: &mut SharedPrefs, key: &str) -> bool {
        if self.prefix.is_empty() {
            return false;
        }
        let mut current = Self::read_scope(p, self.prefix.clone());
        if !current.entries.contains_key(key) {
            return false;
        }
        current.entries.remove(key);
        current.aliases.retain(|_, target| target.as_str() != key);
        write_scope(p, &current);
        true
    }
    pub fn restore_with_saved(&self, p: &mut SharedPrefs, key: &str, saved: &SharedPrefs) -> bool {
        if self.prefix.is_empty() {
            return false;
        }
        let Some(start_raw) = key.strip_prefix(&self.prefix) else {
            return false;
        };
        if base_of_raw(start_raw).as_deref() != Some(start_raw) {
            return false;
        }
        let mut current = Self::read_scope(p, self.prefix.clone());
        if !restore_group(&mut current, start_raw, saved) {
            return false;
        }
        write_scope(p, &current);
        true
    }
    /// Only call this for a listener action, never on a sync miss or playlist removal.
    pub fn on_heart_with_saved(
        &self,
        p: &mut SharedPrefs,
        id: &str,
        title: &str,
        liked: bool,
        saved: &SharedPrefs,
    ) -> bool {
        if self.prefix.is_empty() {
            return false;
        }
        if liked {
            let Some(base_id) = base(id) else {
                return false;
            };
            let scoped = format!("{}{base_id}", self.prefix);
            return self.restore_with_saved(p, &scoped, saved);
        }
        let mut current = Self::read_scope(p, self.prefix.clone());
        if !exclude_in(&mut current, id, title, saved) {
            return false;
        }
        p.values.insert("version".into(), SpValue::Int(1));
        write_scope(p, &current);
        true
    }
    /// Only call this for a listener action, never on a sync miss or playlist removal.
    pub fn on_heart(
        &self,
        p: &mut SharedPrefs,
        id: &str,
        title: &str,
        liked: bool,
        copy: Option<&str>,
    ) -> bool {
        let mut saved = SharedPrefs::default();
        if let (Some(base_id), Some(copy_raw)) = (base(id), copy) {
            saved
                .values
                .insert(base_id, SpValue::String(copy_raw.to_string()));
        }
        self.on_heart_with_saved(p, id, title, liked, &saved)
    }
}

/// A Room row can be the catalog id or a video linked by spotify_match. Keep the actual VK
/// catalog id for playback. Never infer a removal from an unliked row or a partial read.
pub const SAVED_VK: &str = r#"
    SELECT s.id AS song_id, CASE
      WHEN s.id GLOB 'mfb:src:VK:*' THEN substr(s.id,5)
      WHEN s.id GLOB 'src:VK:*' THEN s.id
      ELSE (SELECT m.spotifyId FROM spotify_match m WHERE m.youtubeId=s.id
          AND m.spotifyId GLOB 'src:VK:*' ORDER BY m.isManualOverride DESC,m.matchScore DESC LIMIT 1)
    END AS vk_id, s.likedDate AS saved_at
    FROM song s WHERE s.liked=1 AND (s.id GLOB 'mfb:src:VK:*' OR s.id GLOB 'src:VK:*' OR length(s.id)=11)"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::PrefValue;

    #[test]
    fn list_groups_follow_late_links_only_for_the_active_vk_owner() {
        let saved = saved_of(&[
            ("-8_1_x", "27_2_a"),
            ("27_2_b", "27_3_c"),
            ("-8_1_y", "72_4_d"),
        ]);
        let prefs = prefs_for("27");
        let groups = copy_groups(&saved, &prefs);
        let mut sp = SharedPrefs::default();
        sp.values
            .insert("v1:27:-8_1".into(), SpValue::String("hidden".into()));
        let index = Exclusions::read(&sp, &prefs).with_groups(&groups);
        assert!(index.contains("mfb:src:VK:27_3_rotated"));
        assert!(!index.contains("src:VK:72_4"));
        assert_eq!(
            group_key("src:VK:27_2", &groups),
            group_key("src:VK:-8_1", &groups)
        );
        assert_eq!(index.count(), 1);
        assert_eq!(sp.values.len(), 1);
    }

    fn prefs_for(uid: &str) -> Prefs {
        let mut prefs = Prefs::default();
        prefs.set(crate::keys::vk::USER_ID, PrefValue::String(uid.into()));
        prefs
    }

    fn saved_of(pairs: &[(&str, &str)]) -> SharedPrefs {
        let mut saved = SharedPrefs::default();
        for &(k, v) in pairs {
            saved.values.insert(k.into(), SpValue::String(v.into()));
        }
        saved
    }

    #[test]
    fn exact_vk_id_and_account_survive_android_xml() {
        let prefs = prefs_for("27");
        let mut sp = SharedPrefs::parse(r#"<map><int name="version" value="1"/><string name="v1:27:-47_81">Осень &amp; дождь</string><string name="alias:v1:27:27_33">v1:27:-47_81</string><string name="v1:72:-47_81">Другая запись</string></map>"#).unwrap();
        let x = Exclusions::read(&sp, &prefs);
        assert!(x.contains("mfb:src:VK:-47_81_new"));
        assert!(x.contains("src:VK:27_33"));
        assert!(!x.contains("src:VK:47_81"));
        assert!(!x.contains("src:SOUNDCLOUD:27_33"));
        assert_eq!(x.count(), 1);
        assert!(!x.restore(&mut sp, "v1:72:-47_81"));
        assert!(x.on_heart(&mut sp, "src:VK:27_33", "", true, None));
        assert_eq!(Exclusions::read(&sp, &prefs).count(), 0);
        assert!(sp.values.contains_key("v1:72:-47_81"));
        assert!(x.on_heart(
            &mut sp,
            "src:VK:12_7_private",
            "Лёд & «Снег»",
            false,
            Some("27_3")
        ));
        let xml = sp.to_xml();
        assert!(!xml.contains("private"));
        let x = Exclusions::read(&SharedPrefs::parse(&xml).unwrap(), &prefs);
        assert!(x.contains("src:VK:27_3"));
        assert!(x.contains("src:VK:12_7_changed"));
    }

    #[test]
    fn ignores_malformed_keys() {
        for raw in [
            "",
            "src:VK:1",
            "mfb:spotify:123",
            "src:VK:0_1",
            "src:VK:1_0",
            "mfb:src:VK:1_-3",
            "src:VK:-_12",
            "src:VK:42_a",
            "src:VK:1_2xx",
            "src:YOUTUBE:13_7",
            "1_2",
        ] {
            assert_eq!(base(raw), None);
        }
    }

    #[test]
    fn normalizes_raw_ids_and_finds_only_account_owned_copies() {
        assert_eq!(base_of_raw("-47_81"), Some("-47_81".into()));
        assert_eq!(base_of_raw("-47_81_key_extra"), Some("-47_81".into()));
        assert_eq!(base_of_raw("+47_081_key"), Some("47_81".into()));
        for bad in [
            "",
            "1",
            "0_1",
            "-0_1",
            "1_0",
            "1_-3",
            "src:VK:1_2",
            "mfb:src:VK:1_2",
            " 1_2",
            "1_2 ",
            "42_a",
            "1_2xx",
        ] {
            assert_eq!(base_of_raw(bad), None, "{bad}");
        }

        let mut saved = saved_of(&[
            ("-47_81_old", "27_33_k1"),
            ("-47_81_new", "27_44_k2"),
            ("-47_81_dup", "27_33"),
            ("-47_81_other", "99_55"),
            ("-47_81_bad", "27_0"),
            ("47_81", "27_99"),
        ]);
        saved.values.insert("-47_81_int".into(), SpValue::Int(1));

        assert_eq!(
            owned_copies(&saved, 27, "-47_81_current"),
            vec!["27_33".to_string(), "27_44".to_string()]
        );
        assert!(owned_copies(&saved, 0, "-47_81_current").is_empty());
        assert!(owned_copies(&saved, -27, "-47_81_current").is_empty());
        assert!(owned_copies(&saved, 27, "src:VK:-47_81").is_empty());
    }

    #[test]
    fn rejects_invalid_dangling_cross_account_and_conflicting_aliases_on_read() {
        let prefs = prefs_for("27");
        let mut sp = SharedPrefs::parse(
            r#"<map>
                <int name="version" value="1"/>
                <int name="v1:27:5_6" value="1"/>
                <string name="v1:27:-47_81">Orig</string>
                <string name="v1:27:12_7">Separate</string>
                <string name="v1:27:-47_81_key">Bad access key</string>
                <string name="v1:27:01_2">Bad leading zero</string>
                <string name="v1:27:+1_2">Bad plus</string>
                <string name="v1:27:0_1">Bad zero owner</string>
                <string name="v1:27:1_0">Bad zero audio</string>
                <string name="v1:27:bad">Garbage</string>
                <string name="v1:72:-47_81">Other account</string>
                <string name="v1:270:1_2">Prefix collision</string>
                <string name="alias:v1:27:27_33">v1:27:-47_81</string>
                <string name="alias:v1:27:12_7">v1:27:-47_81</string>
                <string name="alias:v1:27:27_44">v1:27:999_999</string>
                <string name="alias:v1:27:27_55">v1:72:-47_81</string>
                <string name="alias:v1:27:27_66_key">v1:27:-47_81</string>
                <string name="alias:v1:27:27_77">v1:27:27_33</string>
                <string name="alias:alias:v1:27:27_88">v1:27:-47_81</string>
            </map>"#,
        )
        .unwrap();

        let x = Exclusions::read(&sp, &prefs);
        assert_eq!(x.count(), 2);
        assert!(x.contains("src:VK:-47_81"));
        assert!(x.contains("src:VK:12_7"));
        assert!(x.contains("src:VK:27_33"));
        for excluded_no in [
            "src:VK:27_44",
            "src:VK:27_55",
            "src:VK:27_66",
            "src:VK:27_77",
            "src:VK:27_88",
            "src:VK:01_2",
            "src:VK:1_2",
            "src:VK:5_6",
        ] {
            assert!(!x.contains(excluded_no), "{excluded_no}");
        }

        // Restoring 12_7 must also drop the conflicting alias:v1:27:12_7 so it cannot resurrect.
        assert!(x.restore(&mut sp, "v1:27:12_7"));
        let x = Exclusions::read(&SharedPrefs::parse(&sp.to_xml()).unwrap(), &prefs);
        assert_eq!(x.count(), 1);
        assert!(!x.contains("src:VK:12_7"));
        assert!(x.contains("src:VK:-47_81"));
        assert!(sp.values.contains_key("v1:72:-47_81"));
        assert!(sp.values.contains_key("v1:270:1_2"));

        // Restoring target -47_81 leaves no dangling alias and preserves other scopes.
        assert!(x.restore(&mut sp, "v1:27:-47_81"));
        let x = Exclusions::read(&SharedPrefs::parse(&sp.to_xml()).unwrap(), &prefs);
        assert_eq!(x.count(), 0);
        assert!(sp.values.contains_key("v1:72:-47_81"));
        assert!(sp.values.contains_key("v1:270:1_2"));
    }

    #[test]
    fn transitive_pairs_both_directions_access_key_changes_and_ownership() {
        let prefs = prefs_for("27");
        let saved = saved_of(&[
            ("-47_81_k1", "27_10_c1"),
            ("-47_81_k2", "27_20_c2"),
            ("27_20_c3", "27_30_c4"),
            ("-99_5", "72_40"),
            ("27_10", "72_50"),
            ("27_60_a", "27_60_b"),
        ]);
        let mut sp = SharedPrefs::default();
        let x = Exclusions::read(&sp, &prefs);

        // Start from a middle copy under a brand-new access key.
        assert!(x.on_heart_with_saved(&mut sp, "mfb:src:VK:27_20_new", "Song", false, &saved));
        let xml = sp.to_xml();
        for secret in ["_k1", "_k2", "_c1", "_c2", "_c3", "_c4", "_new"] {
            assert!(!xml.contains(secret), "{secret}");
        }

        let x = Exclusions::read(&SharedPrefs::parse(&xml).unwrap(), &prefs);
        assert_eq!(x.count(), 1);
        for hit in [
            "src:VK:-47_81_x",
            "src:VK:27_10_x",
            "src:VK:27_20_x",
            "src:VK:27_30_x",
        ] {
            assert!(x.contains(hit), "{hit}");
        }
        for miss in [
            "src:VK:72_40",
            "src:VK:72_50",
            "src:VK:-99_5",
            "src:VK:27_60",
        ] {
            assert!(!x.contains(miss), "{miss}");
        }

        // Unliking any member of the already-excluded group is a no-op.
        assert!(!x.on_heart_with_saved(&mut sp, "src:VK:27_30_other", "Song", false, &saved));

        // Legacy on_heart also ignores copies owned by another account.
        assert!(x.on_heart(&mut sp, "src:VK:12_7", "Other", false, Some("99_3")));
        let x = Exclusions::read(&sp, &prefs);
        assert!(x.contains("src:VK:12_7"));
        assert!(!x.contains("src:VK:99_3"));

        // Liking any copy removes the entire transitive exclusion group only.
        assert!(x.on_heart_with_saved(&mut sp, "src:VK:27_30_other", "", true, &saved));
        let x = Exclusions::read(&SharedPrefs::parse(&sp.to_xml()).unwrap(), &prefs);
        assert_eq!(x.count(), 1);
        assert!(x.contains("src:VK:12_7"));
        for cleared in [
            "src:VK:-47_81",
            "src:VK:27_10",
            "src:VK:27_20",
            "src:VK:27_30",
        ] {
            assert!(!x.contains(cleared), "{cleared}");
        }
    }

    #[test]
    fn local_scope_ignores_saved_account_pairs() {
        let saved = saved_of(&[("-47_81", "27_33")]);
        for prefs in [Prefs::default(), prefs_for("0"), prefs_for("-5")] {
            assert_eq!(scope(&prefs), "v1:local:");
            let mut sp = SharedPrefs::default();
            let x = Exclusions::read(&sp, &prefs);
            assert!(x.on_heart_with_saved(&mut sp, "src:VK:-47_81", "Local", false, &saved));
            let x = Exclusions::read(&sp, &prefs);
            assert!(x.contains("src:VK:-47_81"));
            assert!(!x.contains("src:VK:27_33"));
        }
    }

    #[test]
    fn merges_separate_offline_entries_and_restores_whole_group() {
        let prefs = prefs_for("27");
        let mut sp = SharedPrefs::parse(
            r#"<map>
                <int name="version" value="1"/>
                <string name="v1:27:-47_81">Orig</string>
                <string name="alias:v1:27:27_10">v1:27:-47_81</string>
                <string name="v1:27:27_20">Copy</string>
                <string name="alias:v1:27:27_25">v1:27:27_20</string>
                <string name="v1:27:55_66">Unrelated</string>
                <string name="alias:v1:27:27_99">v1:27:55_66</string>
            </map>"#,
        )
        .unwrap();
        let saved = saved_of(&[("-47_81_new", "27_20_new"), ("-47_81_old", "27_30")]);

        let x = Exclusions::read(&sp, &prefs);
        assert!(x.on_heart_with_saved(&mut sp, "src:VK:27_20_third", "Copy", false, &saved));
        let x = Exclusions::read(&SharedPrefs::parse(&sp.to_xml()).unwrap(), &prefs);
        assert_eq!(x.count(), 2);
        for hit in [
            "src:VK:-47_81",
            "src:VK:27_10",
            "src:VK:27_20",
            "src:VK:27_25",
            "src:VK:27_30",
            "src:VK:55_66",
            "src:VK:27_99",
        ] {
            assert!(x.contains(hit), "{hit}");
        }
        // Every alias points directly to a surviving canonical entry (no chains).
        for (alias, target) in &x.aliases {
            assert!(!x.entries.contains_key(alias), "{alias}");
            assert!(x.entries.contains_key(target), "{target}");
        }

        // Restoring the newly linked copy clears the entire merged group.
        assert!(x.on_heart_with_saved(&mut sp, "src:VK:27_30", "", true, &saved));
        let x = Exclusions::read(&SharedPrefs::parse(&sp.to_xml()).unwrap(), &prefs);
        assert_eq!(x.count(), 1);
        assert!(x.contains("src:VK:55_66"));
        assert!(x.contains("src:VK:27_99"));
        for cleared in [
            "src:VK:-47_81",
            "src:VK:27_10",
            "src:VK:27_20",
            "src:VK:27_25",
            "src:VK:27_30",
        ] {
            assert!(!x.contains(cleared), "{cleared}");
        }
    }

    #[test]
    fn restore_with_saved_removes_indirect_unmerged_group_and_label_stays_xml_safe() {
        let prefs = prefs_for("27");
        let mut sp = SharedPrefs::parse(
            r#"<map>
                <int name="version" value="1"/>
                <string name="v1:27:10_1">First</string>
                <string name="alias:v1:27:27_3">v1:27:10_1</string>
                <string name="v1:27:27_2">Second</string>
            </map>"#,
        )
        .unwrap();
        let saved = saved_of(&[("27_3_k", "27_2_k")]);
        let x = Exclusions::read(&sp, &prefs);
        assert!(x.restore_with_saved(&mut sp, "v1:27:10_1", &saved));
        assert_eq!(Exclusions::read(&sp, &prefs).count(), 0);

        // Label sanitizing: control chars, blank fallback, emoji at 240 scalar boundary.
        let mut sp = SharedPrefs::default();
        let x = Exclusions::read(&sp, &prefs);
        assert!(x.on_heart(
            &mut sp,
            "src:VK:-47_81",
            " \u{0000}\u{0001}\t\n\r\u{000b}\u{fffe}\u{ffff} ",
            false,
            None
        ));
        let xml = sp.to_xml();
        let round = SharedPrefs::parse(&xml).unwrap();
        assert_eq!(round.get_str("v1:27:-47_81"), Some("VK · 81"));

        let emoji_240 = format!("{}🎵", "a".repeat(239));
        let emoji_241 = format!("{}🎵", "a".repeat(240));
        assert_eq!(label(&emoji_240, "1_2"), emoji_240);
        assert_eq!(label(&emoji_241, "1_2"), "a".repeat(240));
        assert!(x.on_heart(&mut sp, "src:VK:1_2", &emoji_240, false, None));
        let round = SharedPrefs::parse(&sp.to_xml()).unwrap();
        assert_eq!(round.get_str("v1:27:1_2"), Some(emoji_240.as_str()));
    }
}
