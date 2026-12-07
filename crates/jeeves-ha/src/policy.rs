//! How consequential a Home Assistant call is. Anything not known to be
//! harmless asks first: unknown services, unknown entities, area/device
//! targets, and device actions all classify as sensitive.

use jeeves_core::ToolClass;
use serde_json::Value;

use crate::index::Index;

/// Domains whose services always need confirmation.
const SENSITIVE_DOMAINS: &[&str] = &["lock", "alarm_control_panel", "siren", "valve"];

/// Cover device classes that secure the house.
const SENSITIVE_COVER_CLASSES: &[&str] = &["garage", "gate", "door"];

/// Domains whose services are easy to undo (lights, media, scenes, ...).
const REVERSIBLE_DOMAINS: &[&str] = &[
    "automation",
    "button",
    "climate",
    "counter",
    "cover",
    "fan",
    "humidifier",
    "input_boolean",
    "input_button",
    "input_datetime",
    "input_number",
    "input_select",
    "input_text",
    "light",
    "media_player",
    "number",
    "persistent_notification",
    "remote",
    "scene",
    "script",
    "select",
    "switch",
    "timer",
    "todo",
    "tts",
    "vacuum",
    "water_heater",
];

/// Orders classes from least to most consequential.
fn rank(class: ToolClass) -> u8 {
    match class {
        ToolClass::Read => 0,
        ToolClass::ReversibleWrite => 1,
        ToolClass::Sensitive => 2,
        ToolClass::ExternalFacing => 3,
        ToolClass::Destructive => 4,
    }
}

pub fn max_class(a: ToolClass, b: ToolClass) -> ToolClass {
    if rank(b) > rank(a) { b } else { a }
}

/// `*` matches any run of characters; matching ignores case.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let text = text.to_lowercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text.as_str();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(pos) => rest = &rest[pos + part.len()..],
                None => return false,
            }
        }
    }
    true
}

pub struct Classifier<'a> {
    /// The cached entity index; `None` means nothing is known.
    pub index: Option<&'a Index>,
    pub confirm_entities: &'a [String],
}

impl Classifier<'_> {
    fn service_class(&self, domain: &str, service: &str) -> ToolClass {
        match domain {
            "homeassistant" => match service {
                "turn_on" | "turn_off" | "toggle" | "update_entity" => ToolClass::ReversibleWrite,
                s if s.starts_with("reload") => ToolClass::ReversibleWrite,
                // restart, stop, set_location, ...
                _ => ToolClass::Destructive,
            },
            "notify" => ToolClass::ExternalFacing,
            d if SENSITIVE_DOMAINS.contains(&d) => ToolClass::Sensitive,
            d if REVERSIBLE_DOMAINS.contains(&d) => ToolClass::ReversibleWrite,
            _ => ToolClass::Sensitive,
        }
    }

    fn entity_class(&self, entity_id: &str) -> ToolClass {
        if self
            .confirm_entities
            .iter()
            .any(|p| glob_match(p, entity_id))
        {
            return ToolClass::Sensitive;
        }
        let domain = entity_id.split('.').next().unwrap_or("");
        if SENSITIVE_DOMAINS.contains(&domain) {
            return ToolClass::Sensitive;
        }
        let Some(entity) = self.index.and_then(|i| i.get(entity_id)) else {
            // Unknown entity: ask rather than guess.
            return ToolClass::Sensitive;
        };
        if domain == "cover"
            && entity
                .device_class
                .as_deref()
                .is_none_or(|c| SENSITIVE_COVER_CLASSES.contains(&c))
        {
            return ToolClass::Sensitive;
        }
        ToolClass::ReversibleWrite
    }

    /// Class of calling `domain.service` on `entity_ids`. `other_targets`
    /// means areas, devices, floors or labels were targeted, whose entities
    /// can't be checked here.
    pub fn service_call(
        &self,
        domain: &str,
        service: &str,
        entity_ids: &[String],
        other_targets: bool,
    ) -> ToolClass {
        let mut class = self.service_class(domain, service);
        for id in entity_ids {
            class = max_class(class, self.entity_class(id));
        }
        if other_targets {
            class = max_class(class, ToolClass::Sensitive);
        }
        class
    }

    /// Class of an automation's or script's actions: the most consequential
    /// service call anywhere inside (including choose/if/repeat branches).
    pub fn actions(&self, actions: &Value) -> ToolClass {
        let mut class = ToolClass::ReversibleWrite;
        self.walk(actions, &mut class);
        class
    }

    fn walk(&self, value: &Value, class: &mut ToolClass) {
        match value {
            Value::Array(items) => items.iter().for_each(|v| self.walk(v, class)),
            Value::Object(obj) => {
                let call = obj
                    .get("action")
                    .or_else(|| obj.get("service"))
                    .and_then(Value::as_str);
                if let Some(call) = call {
                    let (entity_ids, other) = targets(obj);
                    let found = match call.split_once('.') {
                        Some((domain, service)) => {
                            self.service_call(domain, service, &entity_ids, other)
                        }
                        // Templated or malformed action names can't be checked.
                        None => ToolClass::Sensitive,
                    };
                    *class = max_class(*class, found);
                }
                // Device actions ({"device_id", "domain", "type"}) can't be checked.
                if obj.contains_key("device_id") && obj.contains_key("type") {
                    *class = max_class(*class, ToolClass::Sensitive);
                }
                obj.values().for_each(|v| self.walk(v, class));
            }
            _ => {}
        }
    }
}

/// Entity ids targeted by an action, and whether it also targets areas,
/// devices, floors or labels.
fn targets(obj: &serde_json::Map<String, Value>) -> (Vec<String>, bool) {
    let mut ids = Vec::new();
    let mut other = false;
    let mut collect = |v: &Value| match v {
        Value::String(s) => ids.extend(s.split(',').map(|x| x.trim().to_string())),
        Value::Array(items) => {
            ids.extend(items.iter().filter_map(Value::as_str).map(str::to_string))
        }
        _ => {}
    };
    for holder in [obj.get("target"), obj.get("data")].into_iter().flatten() {
        if let Some(t) = holder.as_object() {
            if let Some(v) = t.get("entity_id") {
                collect(v);
            }
            other |= ["area_id", "device_id", "floor_id", "label_id"]
                .iter()
                .any(|k| t.contains_key(*k));
        }
    }
    if let Some(v) = obj.get("entity_id") {
        collect(v);
    }
    // "all" targets everything in the domain.
    if ids.iter().any(|i| i == "all") {
        other = true;
    }
    (ids, other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::sample_index;
    use serde_json::json;

    fn classify(index: &Index, domain: &str, service: &str, ids: &[&str]) -> ToolClass {
        let c = Classifier {
            index: Some(index),
            confirm_entities: &["button.*dishwasher*".to_string()],
        };
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        c.service_call(domain, service, &ids, false)
    }

    #[test]
    fn service_calls() {
        let i = sample_index();
        use ToolClass::*;
        assert_eq!(
            classify(&i, "light", "turn_on", &["light.bedroom"]),
            ReversibleWrite
        );
        assert_eq!(
            classify(&i, "scene", "turn_on", &["scene.den_relax"]),
            ReversibleWrite
        );
        assert_eq!(
            classify(&i, "cover", "open_cover", &["cover.den_shades"]),
            ReversibleWrite
        );
        assert_eq!(
            classify(&i, "cover", "open_cover", &["cover.garage"]),
            Sensitive
        );
        assert_eq!(classify(&i, "lock", "unlock", &["lock.front"]), Sensitive);
        assert_eq!(
            classify(&i, "homeassistant", "turn_on", &["lock.front"]),
            Sensitive,
            "generic turn_on on a lock"
        );
        assert_eq!(
            classify(&i, "button", "press", &["button.kitchen_dishwasher_stop"]),
            Sensitive,
            "confirm_entities"
        );
        assert_eq!(
            classify(&i, "light", "turn_on", &["light.not_in_index"]),
            Sensitive
        );
        assert_eq!(
            classify(&i, "notify", "mobile_app_phone", &[]),
            ExternalFacing
        );
        assert_eq!(classify(&i, "homeassistant", "restart", &[]), Destructive);
        assert_eq!(classify(&i, "shell_command", "anything", &[]), Sensitive);

        let no_index = Classifier {
            index: None,
            confirm_entities: &[],
        };
        assert_eq!(
            no_index.service_call("light", "turn_on", &["light.bedroom".into()], false),
            Sensitive,
            "nothing known without the index"
        );
        let c = Classifier {
            index: Some(&i),
            confirm_entities: &[],
        };
        assert_eq!(
            c.service_call("light", "turn_on", &[], true),
            Sensitive,
            "area targets"
        );
    }

    #[test]
    fn automation_actions() {
        let i = sample_index();
        let c = Classifier {
            index: Some(&i),
            confirm_entities: &[],
        };
        let sunrise = json!([{
            "action": "light.turn_on",
            "target": {"entity_id": "light.bedroom"},
            "data": {"transition": 1800, "brightness_pct": 100}
        }]);
        assert_eq!(c.actions(&sunrise), ToolClass::ReversibleWrite);

        let hidden_unlock = json!([
            {"delay": "00:01:00"},
            {"choose": [{"conditions": [], "sequence": [
                {"service": "lock.unlock", "entity_id": "lock.front"}
            ]}]}
        ]);
        assert_eq!(c.actions(&hidden_unlock), ToolClass::Sensitive);

        let area = json!([{"action": "light.turn_off", "target": {"area_id": "bedroom"}}]);
        assert_eq!(c.actions(&area), ToolClass::Sensitive);
        let device = json!([{"device_id": "abc", "domain": "light", "type": "turn_on"}]);
        assert_eq!(c.actions(&device), ToolClass::Sensitive);
        let templated = json!([{"action": "{{ x }}"}]);
        assert_eq!(c.actions(&templated), ToolClass::Sensitive);
        let all = json!([{"action": "light.turn_off", "target": {"entity_id": "all"}}]);
        assert_eq!(c.actions(&all), ToolClass::Sensitive);
        let restart = json!([{"action": "homeassistant.restart"}]);
        assert_eq!(c.actions(&restart), ToolClass::Destructive);
    }

    #[test]
    fn globs() {
        assert!(glob_match(
            "button.*dishwasher*",
            "button.kitchen_dishwasher_stop"
        ));
        assert!(glob_match("light.patio*", "light.patio_light"));
        assert!(glob_match("*fan", "light.storage_fan"));
        assert!(glob_match("Light.Bedroom", "light.bedroom"));
        assert!(!glob_match("light.patio*", "light.bedroom"));
        assert!(!glob_match("light.bed", "light.bedroom"));
    }
}
