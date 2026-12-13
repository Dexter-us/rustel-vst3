//! User-editable labels, MIDI tags, and ordering for scanned VST3 plugins.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

static CATALOG_LOCK: Mutex<()> = Mutex::new(());
const FILE_NAME: &str = "directory.tsv";
const BLACKLIST_FILE_NAME: &str = "blacklist.txt";
const USER_INDEXES_FILE_NAME: &str = "user-indexes.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VstSort {
    #[default]
    Name,
    Manufacturer,
    Type,
    Category,
    MidiFirst,
    Manual,
}

impl VstSort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Manufacturer => "Manufacturer",
            Self::Type => "Type",
            Self::Category => "VST3 category",
            Self::MidiFirst => "MIDI usable first",
            Self::Manual => "Manual order",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "name" => Some(Self::Name),
            "manufacturer" => Some(Self::Manufacturer),
            "type" => Some(Self::Type),
            "category" => Some(Self::Category),
            "midi-first" => Some(Self::MidiFirst),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Manufacturer => "manufacturer",
            Self::Type => "type",
            Self::Category => "category",
            Self::MidiFirst => "midi-first",
            Self::Manual => "manual",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginPreference {
    pub label: String,
    pub midi_source: bool,
    pub order: u64,
}

#[derive(Clone, Debug, Default)]
pub struct VstCatalog {
    pub sort: VstSort,
    preferences: HashMap<String, PluginPreference>,
    blacklisted_bundles: Vec<PathBuf>,
    user_indexes: Vec<UserPluginIndex>,
}

#[derive(Clone, Debug)]
pub struct SavedPluginPreference {
    pub key: String,
    pub preference: PluginPreference,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UserPluginIndex {
    pub id: u64,
    pub name: String,
    /// Relative folder paths such as `Synths/Analog`; parents are stored too.
    pub folders: Vec<String>,
    pub members: Vec<UserPluginIndexMember>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UserPluginIndexMember {
    pub plugin_key: String,
    /// Empty means the index root; nested folders use `/` separators.
    pub folder: String,
}

impl VstCatalog {
    pub fn load() -> Result<Self, String> {
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        Self::load_unlocked()
    }

    pub fn preference(&self, key: &str, default_order: u64) -> PluginPreference {
        self.preferences
            .get(key)
            .cloned()
            .unwrap_or(PluginPreference {
                label: String::new(),
                midi_source: false,
                order: default_order,
            })
    }

    pub fn preference_for_plugin(
        &self,
        identity_key: &str,
        legacy_key: &str,
        default_order: u64,
    ) -> PluginPreference {
        self.preferences
            .get(identity_key)
            .cloned()
            .unwrap_or_else(|| self.preference(legacy_key, default_order))
    }

    pub fn legacy_plugin_key(class_id: &str, vendor: &str, name: &str, categories: &str) -> String {
        if class_id.is_empty() {
            format!("{vendor}\t{name}\t{categories}")
        } else {
            class_id.to_owned()
        }
    }

    pub fn plugin_identity_key(legacy_key: &str, bundle: &Path) -> String {
        format!(
            "{}:{}@{}",
            legacy_key.len(),
            legacy_key,
            bundle_path_key(bundle)
        )
    }

    /// Moves old class-ID memberships to the matching bundle-specific keys.
    /// One old entry expands to all bundles that reported that class ID.
    pub fn migrate_user_index_memberships(identities: &[(String, String)]) -> Result<bool, String> {
        let mut by_legacy_key = HashMap::<String, Vec<String>>::new();
        for (legacy_key, identity_key) in identities {
            let identities = by_legacy_key.entry(legacy_key.clone()).or_default();
            if !identities.contains(identity_key) {
                identities.push(identity_key.clone());
            }
        }
        if by_legacy_key.is_empty() {
            return Ok(false);
        }
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let changed = catalog
            .user_indexes
            .iter_mut()
            .fold(false, |changed, index| {
                remap_user_index_members(index, &by_legacy_key) || changed
            });
        if changed {
            catalog.write_user_indexes_unlocked()?;
        }
        Ok(changed)
    }

    pub fn save_directory(
        sort: VstSort,
        preferences: &[SavedPluginPreference],
    ) -> Result<(), String> {
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        catalog.sort = sort;
        for saved in preferences {
            catalog
                .preferences
                .insert(saved.key.clone(), saved.preference.clone());
        }
        catalog.write_unlocked()
    }

    pub fn blacklisted_bundles(&self) -> Vec<PathBuf> {
        self.blacklisted_bundles.clone()
    }

    pub fn user_indexes(&self) -> &[UserPluginIndex] {
        &self.user_indexes
    }

    pub fn create_user_index(name: &str) -> Result<UserPluginIndex, String> {
        let name = valid_index_name(name)?;
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        if catalog
            .user_indexes
            .iter()
            .any(|index| index.name.eq_ignore_ascii_case(&name))
        {
            return Err("A user index with that name already exists.".into());
        }
        let highest_id = catalog
            .user_indexes
            .iter()
            .map(|index| index.id)
            .max()
            .unwrap_or(0);
        let id = highest_id
            .checked_add(1)
            .ok_or_else(|| "The user index limit has been reached.".to_owned())?;
        let index = UserPluginIndex {
            id,
            name,
            ..UserPluginIndex::default()
        };
        catalog.user_indexes.push(index.clone());
        catalog.write_user_indexes_unlocked()?;
        Ok(index)
    }

    pub fn rename_user_index(id: u64, name: &str) -> Result<(), String> {
        let name = valid_index_name(name)?;
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        if catalog
            .user_indexes
            .iter()
            .any(|index| index.id != id && index.name.eq_ignore_ascii_case(&name))
        {
            return Err("A user index with that name already exists.".into());
        }
        let index = catalog
            .user_indexes
            .iter_mut()
            .find(|index| index.id == id)
            .ok_or_else(|| "That user index no longer exists.".to_owned())?;
        index.name = name;
        catalog.write_user_indexes_unlocked()
    }

    pub fn delete_user_index(id: u64) -> Result<(), String> {
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let previous_len = catalog.user_indexes.len();
        catalog.user_indexes.retain(|index| index.id != id);
        if catalog.user_indexes.len() == previous_len {
            return Err("That user index no longer exists.".into());
        }
        catalog.write_user_indexes_unlocked()
    }

    pub fn create_user_subfolder(
        index_id: u64,
        parent_path: &str,
        folder_name: &str,
    ) -> Result<String, String> {
        let parent = normalize_folder_path(parent_path)?;
        let folder_name = valid_folder_name(folder_name)?;
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let index = catalog
            .user_indexes
            .iter_mut()
            .find(|index| index.id == index_id)
            .ok_or_else(|| "That user index no longer exists.".to_owned())?;
        if !parent.is_empty() && !index.folders.contains(&parent) {
            return Err("Choose an existing parent folder first.".into());
        }
        let path = if parent.is_empty() {
            folder_name
        } else {
            format!("{parent}/{folder_name}")
        };
        if index
            .folders
            .iter()
            .any(|folder| folder.eq_ignore_ascii_case(&path))
        {
            return Err("That subfolder already exists.".into());
        }
        index.folders.push(path.clone());
        index
            .folders
            .sort_by_key(|folder| folder.to_ascii_lowercase());
        catalog.write_user_indexes_unlocked()?;
        Ok(path)
    }

    pub fn delete_empty_user_subfolder(index_id: u64, folder_path: &str) -> Result<(), String> {
        let folder = normalize_folder_path(folder_path)?;
        if folder.is_empty() {
            return Err("The root folder cannot be deleted.".into());
        }
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let index = catalog
            .user_indexes
            .iter_mut()
            .find(|index| index.id == index_id)
            .ok_or_else(|| "That user index no longer exists.".to_owned())?;
        if !index.folders.contains(&folder) {
            return Err("That subfolder no longer exists.".into());
        }
        let prefix = format!("{folder}/");
        if index.folders.iter().any(|path| path.starts_with(&prefix))
            || index
                .members
                .iter()
                .any(|member| member.folder == folder || member.folder.starts_with(&prefix))
        {
            return Err("Move or remove the subfolder's contents before deleting it.".into());
        }
        index.folders.retain(|path| path != &folder);
        catalog.write_user_indexes_unlocked()
    }

    /// Adds a plugin to an index or moves its existing entry to another folder.
    pub fn set_user_index_member(
        index_id: u64,
        plugin_key: &str,
        folder_path: &str,
    ) -> Result<(), String> {
        if plugin_key.trim().is_empty() {
            return Err("Choose a scanned plugin first.".into());
        }
        let folder = normalize_folder_path(folder_path)?;
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let index = catalog
            .user_indexes
            .iter_mut()
            .find(|index| index.id == index_id)
            .ok_or_else(|| "That user index no longer exists.".to_owned())?;
        if !folder.is_empty() && !index.folders.contains(&folder) {
            return Err("Choose an existing folder in this index.".into());
        }
        if let Some(member) = index
            .members
            .iter_mut()
            .find(|member| member.plugin_key == plugin_key)
        {
            member.folder = folder;
        } else {
            index.members.push(UserPluginIndexMember {
                plugin_key: plugin_key.to_owned(),
                folder,
            });
        }
        catalog.write_user_indexes_unlocked()
    }

    pub fn remove_user_index_member(index_id: u64, plugin_key: &str) -> Result<(), String> {
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let index = catalog
            .user_indexes
            .iter_mut()
            .find(|index| index.id == index_id)
            .ok_or_else(|| "That user index no longer exists.".to_owned())?;
        index
            .members
            .retain(|member| member.plugin_key != plugin_key);
        catalog.write_user_indexes_unlocked()
    }

    pub fn set_bundle_blacklisted(bundle: &Path, blacklisted: bool) -> Result<(), String> {
        let _guard = CATALOG_LOCK
            .lock()
            .map_err(|_| "Plugin directory settings lock was poisoned.".to_owned())?;
        let mut catalog = Self::load_unlocked()?;
        let key = bundle_path_key(bundle);
        catalog
            .blacklisted_bundles
            .retain(|saved| bundle_path_key(saved) != key);
        if blacklisted {
            catalog.blacklisted_bundles.push(bundle.to_path_buf());
        }
        catalog.write_blacklist_unlocked()
    }

    fn load_unlocked() -> Result<Self, String> {
        let mut catalog = match catalog_file() {
            Some(file) => match fs::read_to_string(file) {
                Ok(contents) => Self::parse(&contents)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
                Err(error) => {
                    return Err(format!("Could not read the plugin directory: {error}"));
                }
            },
            None => Self::default(),
        };
        catalog.blacklisted_bundles = read_blacklisted_bundles_unlocked()?;
        catalog.user_indexes = read_user_indexes_unlocked()?;
        Ok(catalog)
    }

    fn parse(contents: &str) -> Result<Self, String> {
        let mut catalog = Self::default();
        for (line_index, line) in contents.lines().enumerate() {
            if line.is_empty() || line == "RUSTEL_VST_DIRECTORY\t1" {
                continue;
            }
            let fields = line.split('\t').map(unescape_field).collect::<Vec<_>>();
            match fields.first().map(String::as_str) {
                Some("sort") if fields.len() == 2 => {
                    // Older Rustel builds can read the saved directory even
                    // when a newer build adds a sort mode.
                    catalog.sort = VstSort::from_str(&fields[1]).unwrap_or_default();
                }
                Some("plugin") if fields.len() == 5 => {
                    let midi_source = match fields[3].as_str() {
                        "0" => false,
                        "1" => true,
                        _ => {
                            return Err(format!(
                                "Invalid MIDI tag in plugin directory on line {}.",
                                line_index + 1
                            ));
                        }
                    };
                    let order = fields[4]
                        .parse::<u64>()
                        .map_err(|_| format!("Invalid plugin order on line {}.", line_index + 1))?;
                    catalog.preferences.insert(
                        fields[1].clone(),
                        PluginPreference {
                            label: fields[2].clone(),
                            midi_source,
                            order,
                        },
                    );
                }
                _ => {
                    return Err(format!(
                        "Invalid plugin directory entry on line {}.",
                        line_index + 1
                    ));
                }
            }
        }
        Ok(catalog)
    }

    fn serialize(&self) -> String {
        let mut contents = format!("RUSTEL_VST_DIRECTORY\t1\nsort\t{}\n", self.sort.key());
        let mut preferences = self.preferences.iter().collect::<Vec<_>>();
        preferences.sort_by(|left, right| left.0.cmp(right.0));
        for (key, preference) in preferences {
            contents.push_str(&format!(
                "plugin\t{}\t{}\t{}\t{}\n",
                escape_field(key),
                escape_field(&preference.label),
                u8::from(preference.midi_source),
                preference.order
            ));
        }
        contents
    }

    fn write_unlocked(&self) -> Result<(), String> {
        let file = catalog_file()
            .ok_or_else(|| "Could not locate Rustel's shared data folder.".to_owned())?;
        let parent = file
            .parent()
            .ok_or_else(|| "Could not locate the plugin directory settings folder.".to_owned())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the plugin directory folder: {error}"))?;

        fs::write(file, self.serialize())
            .map_err(|error| format!("Could not save the plugin directory: {error}"))
    }

    fn write_blacklist_unlocked(&self) -> Result<(), String> {
        let file = blacklist_file()
            .ok_or_else(|| "Could not locate Rustel's shared data folder.".to_owned())?;
        let parent = file
            .parent()
            .ok_or_else(|| "Could not locate the plugin blacklist folder.".to_owned())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the plugin blacklist folder: {error}"))?;

        let mut contents = serialize_blacklisted_bundles(&self.blacklisted_bundles);
        if !contents.is_empty() {
            contents.push('\n');
        }
        fs::write(file, contents)
            .map_err(|error| format!("Could not save the plugin blacklist: {error}"))
    }

    fn write_user_indexes_unlocked(&self) -> Result<(), String> {
        let file = user_indexes_file()
            .ok_or_else(|| "Could not locate Rustel's shared data folder.".to_owned())?;
        let parent = file
            .parent()
            .ok_or_else(|| "Could not locate the user index folder.".to_owned())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the user index folder: {error}"))?;
        let contents = serde_json::to_vec_pretty(&self.user_indexes)
            .map_err(|error| format!("Could not encode user indexes: {error}"))?;
        fs::write(file, contents).map_err(|error| format!("Could not save user indexes: {error}"))
    }
}

fn read_blacklisted_bundles_unlocked() -> Result<Vec<PathBuf>, String> {
    let Some(file) = blacklist_file() else {
        return Ok(Vec::new());
    };
    let contents = match fs::read_to_string(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Could not read the plugin blacklist: {error}")),
    };
    Ok(parse_blacklisted_bundles(&contents))
}

fn read_user_indexes_unlocked() -> Result<Vec<UserPluginIndex>, String> {
    let Some(file) = user_indexes_file() else {
        return Ok(Vec::new());
    };
    let contents = match fs::read(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Could not read user indexes: {error}")),
    };
    let indexes = serde_json::from_slice::<Vec<UserPluginIndex>>(&contents)
        .map_err(|error| format!("Could not read user indexes: {error}"))?;
    validate_user_indexes(indexes)
}

fn remap_user_index_members(
    index: &mut UserPluginIndex,
    identities: &HashMap<String, Vec<String>>,
) -> bool {
    let mut rewritten = Vec::with_capacity(index.members.len());
    let mut seen = std::collections::HashSet::new();
    for member in &index.members {
        let keys = identities
            .get(&member.plugin_key)
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&member.plugin_key));
        for key in keys {
            if seen.insert(key.clone()) {
                rewritten.push(UserPluginIndexMember {
                    plugin_key: key.clone(),
                    folder: member.folder.clone(),
                });
            }
        }
    }
    if rewritten == index.members {
        false
    } else {
        index.members = rewritten;
        true
    }
}

fn validate_user_indexes(
    mut indexes: Vec<UserPluginIndex>,
) -> Result<Vec<UserPluginIndex>, String> {
    let mut ids = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    for index in &mut indexes {
        let name = valid_index_name(&index.name)?;
        if name != index.name || !ids.insert(index.id) || !names.insert(name.to_ascii_lowercase()) {
            return Err(
                "The saved user index list contains an invalid name or duplicate ID.".into(),
            );
        }
        let mut folder_paths = std::collections::HashSet::new();
        for folder in &index.folders {
            if folder.is_empty() || normalize_folder_path(folder)? != *folder {
                return Err("The saved user index contains an invalid subfolder.".into());
            }
            if !folder_paths.insert(folder.as_str()) {
                return Err("The saved user index contains a duplicate subfolder.".into());
            }
        }
        for folder in &index.folders {
            let mut parent = String::new();
            for part in folder.split('/') {
                if !parent.is_empty() {
                    parent.push('/');
                }
                parent.push_str(part);
                if !folder_paths.contains(parent.as_str()) {
                    return Err("The saved user index is missing a parent folder.".into());
                }
            }
        }
        let mut plugin_keys = std::collections::HashSet::new();
        for member in &index.members {
            if member.plugin_key.trim().is_empty()
                || !plugin_keys.insert(member.plugin_key.as_str())
                || (!member.folder.is_empty() && !index.folders.contains(&member.folder))
            {
                return Err("The saved user index contains an invalid plugin entry.".into());
            }
        }
    }
    Ok(indexes)
}

fn serialize_blacklisted_bundles(bundles: &[PathBuf]) -> String {
    let mut paths = bundles
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    paths.sort_by_key(|path| path.to_ascii_lowercase());
    paths
        .iter()
        .map(|path| escape_field(path))
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_blacklisted_bundles(contents: &str) -> Vec<PathBuf> {
    let mut bundles = Vec::<PathBuf>::new();
    for path in contents.lines().filter(|path| !path.is_empty()) {
        let path = PathBuf::from(unescape_field(path));
        if bundles
            .iter()
            .all(|saved| bundle_path_key(saved) != bundle_path_key(&path))
        {
            bundles.push(path);
        }
    }
    bundles
}

fn bundle_path_key(path: &Path) -> String {
    let normalized = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalized
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn blacklist_file() -> Option<PathBuf> {
    Some(
        std::env::var_os("RUSTEL_CONFIG_DIR")
            .map(PathBuf::from)?
            .join("vst")
            .join(BLACKLIST_FILE_NAME),
    )
}

fn user_indexes_file() -> Option<PathBuf> {
    Some(
        std::env::var_os("RUSTEL_CONFIG_DIR")
            .map(PathBuf::from)?
            .join("vst")
            .join(USER_INDEXES_FILE_NAME),
    )
}

fn valid_index_name(value: &str) -> Result<String, String> {
    let name = value.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("Use a name from 1 to 64 characters for the index.".into());
    }
    Ok(name.to_owned())
}

fn valid_folder_name(value: &str) -> Result<String, String> {
    let name = value.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.chars().count() > 64
        || name.chars().any(char::is_control)
    {
        return Err("Use a subfolder name without slashes or path markers.".into());
    }
    Ok(name.to_owned())
}

fn normalize_folder_path(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    value
        .split('/')
        .map(valid_folder_name)
        .collect::<Result<Vec<_>, _>>()
        .map(|parts| parts.join("/"))
}

fn catalog_file() -> Option<PathBuf> {
    Some(
        std::env::var_os("RUSTEL_CONFIG_DIR")
            .map(PathBuf::from)?
            .join("vst")
            .join(FILE_NAME),
    )
}

fn escape_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape_field(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            unescaped.push(character);
            continue;
        }
        match characters.next() {
            Some('t') => unescaped.push('\t'),
            Some('n') => unescaped.push('\n'),
            Some('r') => unescaped.push('\r'),
            Some('\\') => unescaped.push('\\'),
            Some(other) => {
                unescaped.push('\\');
                unescaped.push(other);
            }
            None => unescaped.push('\\'),
        }
    }
    unescaped
}

#[cfg(test)]
mod tests {
    use super::{
        PluginPreference, UserPluginIndex, UserPluginIndexMember, VstCatalog, VstSort,
        escape_field, parse_blacklisted_bundles, remap_user_index_members,
        serialize_blacklisted_bundles, unescape_field, validate_user_indexes,
    };
    use std::{collections::HashMap, path::PathBuf};

    #[test]
    fn escaped_directory_fields_round_trip() {
        let value = "Keys\tPiano\\Synth\nLine 2";
        assert_eq!(unescape_field(&escape_field(value)), value);
    }

    #[test]
    fn sort_modes_have_stable_labels_and_keys() {
        for sort in [
            VstSort::Name,
            VstSort::Manufacturer,
            VstSort::Type,
            VstSort::Category,
            VstSort::MidiFirst,
            VstSort::Manual,
        ] {
            assert!(!sort.label().is_empty());
            assert_eq!(VstSort::from_str(sort.key()), Some(sort));
        }
    }

    #[test]
    fn preferences_keep_custom_labels_midi_tags_and_manual_order() {
        let mut catalog = VstCatalog {
            sort: VstSort::Manual,
            ..VstCatalog::default()
        };
        catalog.preferences.insert(
            "class-id".into(),
            PluginPreference {
                label: "My Arp".into(),
                midi_source: true,
                order: 42,
            },
        );
        let loaded = VstCatalog::parse(&catalog.serialize()).expect("saved directory should parse");
        let preference = loaded.preference("class-id", 0);
        assert_eq!(loaded.sort, VstSort::Manual);
        assert_eq!(preference.label, "My Arp");
        assert!(preference.midi_source);
        assert_eq!(preference.order, 42);
        assert_eq!(VstCatalog::default().sort, VstSort::Name);
    }

    #[test]
    fn blacklist_file_round_trips_without_changing_the_plugin_directory_format() {
        let mut catalog = VstCatalog {
            sort: VstSort::Manual,
            ..VstCatalog::default()
        };
        catalog.preferences.insert(
            "class-id".into(),
            PluginPreference {
                label: "My Arp".into(),
                midi_source: true,
                order: 42,
            },
        );

        let loaded = VstCatalog::parse(&catalog.serialize()).expect("saved directory should parse");
        assert!(!catalog.serialize().contains("bundle\t"));
        assert_eq!(
            loaded.preference("class-id", 0),
            catalog.preference("class-id", 0)
        );
        let blacklisted = vec![PathBuf::from("C:/Audio/Bad.vst3")];
        assert_eq!(
            parse_blacklisted_bundles(&serialize_blacklisted_bundles(&blacklisted)),
            blacklisted
        );
    }

    #[test]
    fn old_plugin_directory_files_load_without_blacklist_entries() {
        let contents = "RUSTEL_VST_DIRECTORY\t1\nsort\tname\nplugin\tclass\tlabel\t0\t0\n";
        let catalog = VstCatalog::parse(contents).expect("old directory should parse");
        assert!(catalog.blacklisted_bundles.is_empty());
        assert_eq!(catalog.preference("class", 0).label, "label");
    }

    #[test]
    fn unknown_sort_modes_fall_back_without_losing_saved_plugin_preferences() {
        let contents = "RUSTEL_VST_DIRECTORY\t1\nsort\tfuture-sort\nplugin\tclass\tlabel\t1\t8\n";
        let catalog = VstCatalog::parse(contents).expect("future sort should remain readable");
        assert_eq!(catalog.sort, VstSort::Name);
        assert_eq!(catalog.preference("class", 0).label, "label");
        assert!(catalog.preference("class", 0).midi_source);
    }

    #[test]
    fn user_indexes_keep_nested_folders_and_reuse_master_plugin_keys() {
        let indexes = vec![
            UserPluginIndex {
                id: 1,
                name: "Keys".into(),
                folders: vec!["Synths".into(), "Synths/Analog".into()],
                members: vec![UserPluginIndexMember {
                    plugin_key: "class-1".into(),
                    folder: "Synths/Analog".into(),
                }],
            },
            UserPluginIndex {
                id: 2,
                name: "Favorites".into(),
                members: vec![UserPluginIndexMember {
                    plugin_key: "class-1".into(),
                    folder: String::new(),
                }],
                ..UserPluginIndex::default()
            },
        ];
        let encoded = serde_json::to_vec(&indexes).expect("encode user indexes");
        let decoded =
            validate_user_indexes(serde_json::from_slice(&encoded).expect("decode user indexes"))
                .expect("validate user indexes");
        assert_eq!(decoded, indexes);
    }

    #[test]
    fn plugin_identity_includes_bundle_path_and_keeps_legacy_preferences_readable() {
        let first =
            VstCatalog::plugin_identity_key("class-1", &PathBuf::from("Plugins/first.vst3"));
        let second =
            VstCatalog::plugin_identity_key("class-1", &PathBuf::from("Plugins/second.vst3"));
        assert_ne!(first, second);

        let mut catalog = VstCatalog::default();
        catalog.preferences.insert(
            "class-1".into(),
            PluginPreference {
                label: "Original label".into(),
                midi_source: true,
                order: 12,
            },
        );
        assert_eq!(
            catalog.preference_for_plugin(&first, "class-1", 99),
            PluginPreference {
                label: "Original label".into(),
                midi_source: true,
                order: 12,
            }
        );
        catalog.preferences.insert(
            first.clone(),
            PluginPreference {
                label: "First copy".into(),
                midi_source: false,
                order: 1,
            },
        );
        assert_eq!(
            catalog.preference_for_plugin(&first, "class-1", 99).label,
            "First copy"
        );
        assert_eq!(
            catalog.preference_for_plugin(&second, "class-1", 99).label,
            "Original label"
        );
    }

    #[test]
    fn legacy_user_index_memberships_expand_to_each_matching_bundle() {
        let mut index = UserPluginIndex {
            id: 1,
            name: "Favorites".into(),
            folders: vec!["Synths".into()],
            members: vec![UserPluginIndexMember {
                plugin_key: "class-1".into(),
                folder: "Synths".into(),
            }],
        };
        let identities = HashMap::from([(
            "class-1".to_owned(),
            vec!["copy-a".to_owned(), "copy-b".to_owned()],
        )]);

        assert!(remap_user_index_members(&mut index, &identities));
        assert_eq!(
            index.members,
            vec![
                UserPluginIndexMember {
                    plugin_key: "copy-a".into(),
                    folder: "Synths".into(),
                },
                UserPluginIndexMember {
                    plugin_key: "copy-b".into(),
                    folder: "Synths".into(),
                },
            ]
        );
        assert!(!remap_user_index_members(&mut index, &identities));
    }

    #[test]
    fn user_indexes_reject_unsafe_or_missing_folder_paths() {
        let unsafe_path = UserPluginIndex {
            id: 1,
            name: "Bad".into(),
            folders: vec!["../outside".into()],
            ..UserPluginIndex::default()
        };
        assert!(validate_user_indexes(vec![unsafe_path]).is_err());

        let missing_parent = UserPluginIndex {
            id: 2,
            name: "Bad tree".into(),
            folders: vec!["Synths/Analog".into()],
            ..UserPluginIndex::default()
        };
        assert!(validate_user_indexes(vec![missing_parent]).is_err());
    }
}
