//! A searchable snapshot of Home Assistant entities: id, name, area, state.

use std::collections::HashMap;

use serde::Serialize;

use crate::client::EntityState;

#[derive(Debug, Clone, Serialize)]
pub struct IndexedEntity {
    pub entity_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
    /// Config id of an automation or script (for the config API).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_id: Option<String>,
}

impl IndexedEntity {
    pub fn domain(&self) -> &str {
        self.entity_id.split('.').next().unwrap_or("")
    }
}

#[derive(Debug, Default)]
pub struct Index {
    entities: Vec<IndexedEntity>,
    by_id: HashMap<String, usize>,
}

/// Lowercase, with curly apostrophes made straight ("Lady’s" = "lady's").
fn norm(s: &str) -> String {
    s.to_lowercase().replace(['\u{2019}', '\u{2018}'], "'")
}

impl Index {
    pub fn build(states: Vec<EntityState>, areas: &HashMap<String, String>) -> Self {
        let mut entities: Vec<IndexedEntity> = states
            .into_iter()
            .map(|s| IndexedEntity {
                name: s.friendly_name().to_string(),
                area: areas.get(&s.entity_id).cloned(),
                device_class: s.attr_str("device_class").map(str::to_string),
                config_id: match s.domain() {
                    "automation" | "script" => s.attr_str("id").map(str::to_string),
                    _ => None,
                },
                state: s.state,
                entity_id: s.entity_id,
            })
            .collect();
        entities.sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
        let by_id = entities
            .iter()
            .enumerate()
            .map(|(i, e)| (e.entity_id.clone(), i))
            .collect();
        Self { entities, by_id }
    }

    pub fn get(&self, entity_id: &str) -> Option<&IndexedEntity> {
        self.by_id.get(entity_id).map(|&i| &self.entities[i])
    }

    pub fn len(&self) -> usize {
        self.entities.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &IndexedEntity> {
        self.entities.iter()
    }

    /// Entities matching every word of `query` (in the name, area or id),
    /// optionally limited to a domain and an area, best matches first.
    pub fn search(
        &self,
        query: Option<&str>,
        domain: Option<&str>,
        area: Option<&str>,
        limit: usize,
    ) -> (Vec<&IndexedEntity>, usize) {
        let words: Vec<String> = query
            .map(norm)
            .unwrap_or_default()
            .split(|c: char| c.is_whitespace() || c == '_' || c == '.')
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect();
        let area = area.map(norm);
        let mut hits: Vec<(u32, &IndexedEntity)> = self
            .entities
            .iter()
            .filter(|e| domain.is_none_or(|d| e.domain() == d))
            .filter(|e| {
                area.as_ref()
                    .is_none_or(|a| e.area.as_deref().is_some_and(|ea| norm(ea).contains(a)))
            })
            .filter_map(|e| {
                let name = norm(&e.name);
                let area = e.area.as_deref().map(norm).unwrap_or_default();
                let id = e.entity_id.replace('_', " ");
                let mut score = 0;
                for w in &words {
                    let s = 3 * u32::from(name.contains(w.as_str()))
                        + 2 * u32::from(area.contains(w.as_str()))
                        + u32::from(id.contains(w.as_str()));
                    if s == 0 {
                        return None;
                    }
                    score += s;
                }
                Some((score, e))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let total = hits.len();
        (
            hits.into_iter().take(limit).map(|(_, e)| e).collect(),
            total,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn sample_index() -> Index {
        let states: Vec<EntityState> = serde_json::from_value(json!([
            {"entity_id": "light.bedroom", "state": "off", "attributes": {"friendly_name": "Bedroom"}},
            {"entity_id": "light.den_left_reading_light", "state": "on", "attributes": {"friendly_name": "Den left reading light"}},
            {"entity_id": "light.ladys_light", "state": "off", "attributes": {"friendly_name": "Lady’s light"}},
            {"entity_id": "scene.den_relax", "state": "scening", "attributes": {"friendly_name": "Den Relax"}},
            {"entity_id": "cover.den_shades", "state": "open", "attributes": {"friendly_name": "Den shades", "device_class": "shade"}},
            {"entity_id": "cover.garage", "state": "closed", "attributes": {"friendly_name": "Garage door", "device_class": "garage"}},
            {"entity_id": "lock.front", "state": "locked", "attributes": {"friendly_name": "Front door"}},
            {"entity_id": "button.kitchen_dishwasher_stop", "state": "unknown", "attributes": {"friendly_name": "Dishwasher stop"}},
            {"entity_id": "sun.sun", "state": "below_horizon", "attributes": {"friendly_name": "Sun"}}
        ]))
        .unwrap();
        let areas = HashMap::from([
            ("light.bedroom".to_string(), "Master Bedroom".to_string()),
            (
                "light.den_left_reading_light".to_string(),
                "Den".to_string(),
            ),
            ("light.ladys_light".to_string(), "Lady's Den".to_string()),
            ("cover.den_shades".to_string(), "Den".to_string()),
        ]);
        Index::build(states, &areas)
    }

    fn ids(hits: (Vec<&IndexedEntity>, usize)) -> Vec<String> {
        hits.0.iter().map(|e| e.entity_id.clone()).collect()
    }

    #[test]
    fn search_by_words_area_and_domain() {
        let i = sample_index();
        assert_eq!(i.len(), 9);
        assert_eq!(
            ids(i.search(Some("bedroom"), Some("light"), None, 10)),
            ["light.bedroom"]
        );
        assert_eq!(
            ids(i.search(None, Some("light"), Some("den"), 10)),
            ["light.den_left_reading_light", "light.ladys_light"],
            "area filter is a substring match"
        );
        assert_eq!(
            ids(i.search(Some("lady's light"), None, None, 10)),
            ["light.ladys_light"],
            "curly apostrophe"
        );
        assert_eq!(
            ids(i.search(Some("den reading"), None, None, 10)),
            ["light.den_left_reading_light"]
        );
        let (hits, total) = i.search(Some("den"), None, None, 2);
        assert_eq!((hits.len(), total), (2, 4));
        assert!(i.search(Some("kitchen sink"), None, None, 10).0.is_empty());
        assert_eq!(
            i.get("cover.garage").unwrap().device_class.as_deref(),
            Some("garage")
        );
    }
}
