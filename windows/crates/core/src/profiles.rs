//! Pro Mode profiles: named instruction sets for Instruct Pro cleanup and
//! Gemini vocabulary hints (`%APPDATA%\WhisprGo\profiles.json`).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProProfile {
    pub id: Uuid,
    pub name: String,
    pub prompt: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredProfiles {
    profiles: Vec<ProProfile>,
    selected_profile_id: Option<Uuid>,
}

#[derive(Clone, Debug)]
pub struct ProProfileStore {
    profiles: Vec<ProProfile>,
    selected_profile_id: Uuid,
}

pub const STANDARD_PROFILE_ID: Uuid = Uuid::from_u128(1);
pub const MAX_NAME_CHARS: usize = 48;
pub const MAX_PROMPT_CHARS: usize = 12_000;

fn standard_profile() -> ProProfile {
    ProProfile {
        id: STANDARD_PROFILE_ID,
        name: "Standard".into(),
        prompt: String::new(),
    }
}

impl Default for ProProfileStore {
    fn default() -> Self {
        Self {
            profiles: vec![standard_profile()],
            selected_profile_id: STANDARD_PROFILE_ID,
        }
    }
}

impl ProProfileStore {
    pub fn load() -> Self {
        let Ok(bytes) = std::fs::read(crate::paths::profiles_file()) else {
            return Self::default();
        };
        let Ok(stored) = serde_json::from_slice::<StoredProfiles>(&bytes) else {
            return Self::default();
        };
        let profiles: Vec<_> = stored
            .profiles
            .into_iter()
            .filter(|p| !p.name.trim().is_empty())
            .collect();
        if profiles.is_empty() {
            return Self::default();
        }
        let selected = stored
            .selected_profile_id
            .filter(|id| profiles.iter().any(|p| p.id == *id))
            .unwrap_or(profiles[0].id);
        Self {
            profiles,
            selected_profile_id: selected,
        }
    }

    fn persist(&self) {
        let stored = StoredProfiles {
            profiles: self.profiles.clone(),
            selected_profile_id: Some(self.selected_profile_id),
        };
        if let Ok(json) = serde_json::to_vec_pretty(&stored)
            && let Err(error) = crate::paths::write_atomic(&crate::paths::profiles_file(), &json)
        {
            log::warn!("Could not save Pro profiles: {error}");
        }
    }

    pub fn profiles(&self) -> &[ProProfile] {
        &self.profiles
    }

    pub fn selected_profile_id(&self) -> Uuid {
        self.selected_profile_id
    }

    pub fn selected_profile(&self) -> &ProProfile {
        self.profiles
            .iter()
            .find(|p| p.id == self.selected_profile_id)
            .unwrap_or(&self.profiles[0])
    }

    pub fn select(&mut self, id: Uuid) {
        if self.selected_profile_id != id && self.profiles.iter().any(|p| p.id == id) {
            self.selected_profile_id = id;
            self.persist();
        }
    }

    pub fn create(&mut self) -> ProProfile {
        let profile = ProProfile {
            id: Uuid::new_v4(),
            name: self.unique_new_name(),
            prompt: String::new(),
        };
        self.profiles.push(profile.clone());
        self.selected_profile_id = profile.id;
        self.persist();
        profile
    }

    pub fn update(&mut self, id: Uuid, name: &str, prompt: &str) {
        let clean = name.trim();
        if clean.is_empty() {
            return;
        }
        if let Some(profile) = self.profiles.iter_mut().find(|p| p.id == id) {
            profile.name = clean.chars().take(MAX_NAME_CHARS).collect();
            profile.prompt = prompt.chars().take(MAX_PROMPT_CHARS).collect();
            self.persist();
        }
    }

    pub fn remove(&mut self, id: Uuid) {
        if self.profiles.len() <= 1 {
            return;
        }
        if let Some(index) = self.profiles.iter().position(|p| p.id == id) {
            self.profiles.remove(index);
            if self.selected_profile_id == id {
                self.selected_profile_id = self.profiles[index.min(self.profiles.len() - 1)].id;
            }
            self.persist();
        }
    }

    pub fn select_next(&mut self) -> ProProfile {
        let current = self
            .profiles
            .iter()
            .position(|p| p.id == self.selected_profile_id)
            .unwrap_or(0);
        let next = self.profiles[(current + 1) % self.profiles.len()].clone();
        self.select(next.id);
        next
    }

    fn unique_new_name(&self) -> String {
        let taken = |name: &str| self.profiles.iter().any(|p| p.name == name);
        if !taken("New Profile") {
            return "New Profile".into();
        }
        (2..)
            .map(|n| format!("New Profile {n}"))
            .find(|name| !taken(name))
            .unwrap()
    }
}
