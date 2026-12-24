//! Format-agnostic metadata model: an ordered list of grouped key/value pairs.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaEntry {
    pub group: &'static str,
    pub key: &'static str,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub entries: Vec<MetaEntry>,
}

impl Metadata {
    pub fn push(&mut self, group: &'static str, key: &'static str, value: impl Into<String>) {
        self.entries.push(MetaEntry { group, key, value: value.into() });
    }

    /// Push only if the value is present (formats mark undefined fields in many ways).
    pub fn push_opt<T: ToString>(&mut self, group: &'static str, key: &'static str, value: Option<T>) {
        if let Some(v) = value {
            let s = v.to_string();
            if !s.is_empty() {
                self.push(group, key, s);
            }
        }
    }

    pub fn get(&self, group: &str, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.group == group && e.key == key)
            .map(|e| e.value.as_str())
    }

    /// Groups in first-seen order.
    pub fn groups(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        for e in &self.entries {
            if !out.contains(&e.group) {
                out.push(e.group);
            }
        }
        out
    }
}
