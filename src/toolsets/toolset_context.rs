//! Toolset context: a flat set of named parameters and role bindings, with a section of overrides per toolset, and the
//! explicit list of the toolsets of the session (`agent-sessions/toolsets#FR-3`, `FR-25`). It is a
//! named entity of one level, and it holds no secret: parameters and references only (`agent-sessions/toolsets#FR-3`,
//! `FR-5`, `FR-17`, `agent-sessions#DEC-5`, `agent-sessions#CON-3`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::{ToolsetsError, ToolsetsResult};
use crate::secret::{DefaultSecretDetector, SecretDetector};

/// Level at which a toolset context lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-rs", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContextLevel {
    /// The user level.
    User,
    /// The shared level. The 0.1 name of this level, `project`, is still accepted when read and never written.
    #[serde(alias = "project")]
    Shared,
    /// The session level.
    Session,
}

/// Secret detector shared by a context or a toolset. It is neither shown, nor compared, nor serialized: two values that
/// differ only by their detector are equal.
#[derive(Clone)]
pub(in crate::toolsets) struct SharedDetector(Arc<dyn SecretDetector>);

impl SharedDetector {
    /// Wraps the detector given by the host.
    pub(in crate::toolsets) fn new(detector: Arc<dyn SecretDetector>) -> Self {
        Self(detector)
    }

    /// Returns the detector.
    pub(in crate::toolsets) fn get(&self) -> &dyn SecretDetector {
        &*self.0
    }
}

impl Default for SharedDetector {
    fn default() -> Self {
        Self(Arc::new(DefaultSecretDetector))
    }
}

impl PartialEq for SharedDetector {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Named toolset context. It holds parameters and references only: a value that looks like a secret is refused.
#[derive(Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "ts-rs", derive(ts_rs::TS))]
#[non_exhaustive]
pub struct ToolsetContext {
    name: String,
    level: ContextLevel,
    parameters: BTreeMap<String, Value>,
    roles: BTreeMap<String, String>,
    overrides: BTreeMap<String, BTreeMap<String, Value>>,
    /// Names of the toolsets of the session, in the order of the additions, without duplicates. It is the only place
    /// where the right of access to toolsets lives (`agent-sessions#BR-2`, `agent-sessions/toolsets#FR-3`, `FR-25`).
    /// An empty list is not written; a stored context without the key reads with an empty list. Under `ts-rs`, the
    /// `skip_serializing_if` makes the declared field optional (`serde-compat`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    toolsets: Vec<String>,
    #[serde(skip)]
    detector: SharedDetector,
}

impl fmt::Debug for ToolsetContext {
    /// Shows the same fields as before the detector existed, then `..`: the detector never appears.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolsetContext")
            .field("name", &self.name)
            .field("level", &self.level)
            .field("parameters", &self.parameters)
            .field("roles", &self.roles)
            .field("overrides", &self.overrides)
            .field("toolsets", &self.toolsets)
            .finish_non_exhaustive()
    }
}

/// Values resolved for a session.
///
/// It holds the parameters of each toolset, the parameters shared with the rest of the context, the sorted names of
/// the bound roles, and the names of the toolsets of the session, in the order of the context. The references of the
/// roles do not appear here.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ResolvedContext {
    toolsets: BTreeMap<String, BTreeMap<String, Value>>,
    shared: BTreeMap<String, Value>,
    roles: Vec<String>,
    session_toolsets: Vec<String>,
}

impl ResolvedContext {
    /// Returns the resolved parameters of each toolset, by toolset name then parameter name.
    #[must_use]
    pub const fn toolsets(&self) -> &BTreeMap<String, BTreeMap<String, Value>> {
        &self.toolsets
    }

    /// Returns the parameters of the context that belong to no toolset in particular.
    #[must_use]
    pub const fn shared(&self) -> &BTreeMap<String, Value> {
        &self.shared
    }

    /// Returns the sorted names of the bound roles.
    #[must_use]
    pub fn roles(&self) -> &[String] {
        &self.roles
    }

    /// Returns the names of the toolsets of the session, a copy of the context list in its order. A context without a
    /// toolset presents no toolset (`agent-sessions#DEC-16`).
    #[must_use]
    pub fn toolset_names(&self) -> &[String] {
        &self.session_toolsets
    }
}

impl ToolsetContext {
    /// Builds an empty context.
    ///
    /// # Errors
    ///
    /// Returns [`ToolsetsError::InvalidContext`] when the name is empty.
    pub fn new(name: String, level: ContextLevel) -> ToolsetsResult<Self> {
        if name.is_empty() {
            return Err(ToolsetsError::InvalidContext {
                name,
                reason: "the context name is empty",
            });
        }
        Ok(Self {
            name,
            level,
            parameters: BTreeMap::new(),
            roles: BTreeMap::new(),
            overrides: BTreeMap::new(),
            toolsets: Vec::new(),
            detector: SharedDetector::default(),
        })
    }

    /// Replaces the detector that judges the next calls of `with_parameter`, `with_role`, `with_override` and `resolve`.
    /// The detector of the host replaces the default one entirely. Entries already added are not judged again: see
    /// [`ToolsetContext::check`].
    #[must_use]
    pub fn with_secret_detector(mut self, detector: Arc<dyn SecretDetector>) -> Self {
        self.detector = SharedDetector::new(detector);
        self
    }

    /// Tells whether no value and no role reference of the context looks like a secret for `detector`. The host calls it
    /// on a loaded context, since deserialization applies the default detector only.
    #[must_use]
    pub fn check(&self, detector: &dyn SecretDetector) -> bool {
        let values_clean = self
            .parameters
            .values()
            .chain(self.overrides.values().flat_map(BTreeMap::values))
            .all(|value| !value_looks_like_secret(value, detector));
        values_clean
            && !self
                .roles
                .values()
                .any(|reference| detector.looks_like_secret(reference))
    }

    /// Adds a parameter, replacing an earlier value of the same name.
    ///
    /// Returns the name of the context. Read by the storage, which keys the context by its name.
    #[cfg_attr(
        feature = "ts-rs",
        expect(
            clippy::same_name_method,
            reason = "the `TS` derive implements the `name` associated function of `ts_rs::TS`; the accessor takes `&self` and the trait function takes `&Config`, so method resolution never sees an ambiguity"
        )
    )]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// # Errors
    ///
    /// Returns [`ToolsetsError::InvalidContext`] when the name is empty or when the value looks like a secret.
    pub fn with_parameter(mut self, name: String, value: Value) -> ToolsetsResult<Self> {
        check_entry(&name, &value, self.detector.get())?;
        let _previous = self.parameters.insert(name, value);
        Ok(self)
    }

    /// Binds a role to a reference that the host resolves.
    ///
    /// # Errors
    ///
    /// Returns [`ToolsetsError::InvalidContext`] when the role name is empty, or when the reference looks like a secret.
    pub fn with_role(mut self, role: String, reference: String) -> ToolsetsResult<Self> {
        if role.is_empty() {
            return Err(ToolsetsError::InvalidContext {
                name: role,
                reason: "the role name is empty",
            });
        }
        if self.detector.get().looks_like_secret(&reference) {
            return Err(ToolsetsError::InvalidContext {
                name: role,
                reason: "the reference looks like a secret: a context holds references the host resolves, never a secret",
            });
        }
        let _previous = self.roles.insert(role, reference);
        Ok(self)
    }

    /// Sets an override of one parameter for one toolset.
    ///
    /// # Errors
    ///
    /// Returns [`ToolsetsError::InvalidContext`] when the toolset or parameter name is empty, or when the value looks
    /// like a secret.
    pub fn with_override(mut self, toolset: String, name: String, value: Value) -> ToolsetsResult<Self> {
        if toolset.is_empty() {
            return Err(ToolsetsError::InvalidContext {
                name: toolset,
                reason: "the toolset name of an override is empty",
            });
        }
        check_entry(&name, &value, self.detector.get())?;
        let _previous = self.overrides.entry(toolset).or_default().insert(name, value);
        Ok(self)
    }

    /// Lists one toolset of the session. The list is ordered by addition and holds no duplicate: a name already listed
    /// is kept as is. An empty or blank name is refused, like the other fields of the context. This list is the only
    /// place where the right of access to toolsets lives (`agent-sessions#BR-2`, `agent-sessions/toolsets#FR-3`, `FR-25`).
    ///
    /// # Errors
    ///
    /// Returns [`ToolsetsError::InvalidContext`] when the name is empty or blank.
    pub fn with_toolset(mut self, name: String) -> ToolsetsResult<Self> {
        if name.trim().is_empty() {
            return Err(ToolsetsError::InvalidContext {
                name,
                reason: "the toolset name is empty",
            });
        }
        if !self.toolsets.contains(&name) {
            self.toolsets.push(name);
        }
        Ok(self)
    }

    /// Returns the names of the toolsets of the session, in the order of the additions.
    #[must_use]
    pub fn toolset_names(&self) -> &[String] {
        &self.toolsets
    }

    /// Returns the role bindings as `(role, reference)` pairs, sorted by role name, including after a serialization
    /// round trip (`agent-sessions/toolsets#FR-23`, `AC-22`). Read-only, for the host, which resolves each reference
    /// (to an MCP server for example) without depending on the serialized form. Nothing this returns reaches the
    /// model or the resolved context (`agent-sessions#CON-3`).
    #[must_use]
    pub fn role_references(&self) -> Vec<(String, String)> {
        self.roles.clone().into_iter().collect()
    }

    /// Resolves the context against the default values declared by the toolsets of the agent, given as
    /// `(toolset, parameter, value)`. For a toolset parameter, the override wins over the context parameter, which wins
    /// over the default. Two defaults for the same toolset and parameter are refused, never settled silently.
    ///
    /// # Errors
    ///
    /// Returns [`ToolsetsError::InvalidContext`] when a toolset or parameter name is empty, when a default value looks
    /// like a secret, or when two defaults declare the same parameter of the same toolset. The name of a duplicate error
    /// is `toolset.parameter`.
    pub fn resolve<I>(&self, defaults: I) -> ToolsetsResult<ResolvedContext>
    where
        I: IntoIterator<Item = (String, String, Value)>,
    {
        let mut defaults_by_toolset: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for (toolset, name, value) in defaults {
            if toolset.is_empty() {
                return Err(ToolsetsError::InvalidContext {
                    name: toolset,
                    reason: "the toolset name of a default is empty",
                });
            }
            check_entry(&name, &value, self.detector.get())?;
            let table = defaults_by_toolset.entry(toolset.clone()).or_default();
            if table.contains_key(&name) {
                return Err(ToolsetsError::InvalidContext {
                    name: format!("{toolset}.{name}"),
                    reason: "two defaults declare the same parameter of the same toolset",
                });
            }
            let _previous = table.insert(name, value);
        }
        let toolset_names: BTreeSet<String> = defaults_by_toolset
            .keys()
            .chain(self.overrides.keys())
            .cloned()
            .collect();
        let mut toolsets = BTreeMap::new();
        for toolset in toolset_names {
            // Lowest priority first: the default, then the context parameter, then the override of the toolset.
            let mut table = defaults_by_toolset.get(&toolset).cloned().unwrap_or_default();
            for (name, value) in &self.parameters {
                let _previous = table.insert(name.clone(), value.clone());
            }
            let overrides = self.overrides.get(&toolset).into_iter().flatten();
            for (name, value) in overrides {
                let _previous = table.insert(name.clone(), value.clone());
            }
            let _previous = toolsets.insert(toolset, table);
        }
        let roles: Vec<String> = self.roles.keys().cloned().collect();
        Ok(ResolvedContext {
            toolsets,
            shared: self.parameters.clone(),
            roles,
            session_toolsets: self.toolsets.clone(),
        })
    }
}

impl<'de> Deserialize<'de> for ToolsetContext {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Record {
            name: String,
            level: ContextLevel,
            parameters: BTreeMap<String, Value>,
            roles: BTreeMap<String, String>,
            overrides: BTreeMap<String, BTreeMap<String, Value>>,
            #[serde(default)]
            toolsets: Vec<String>,
        }
        let record = Record::deserialize(deserializer)?;
        let fail = |error: ToolsetsError| <D::Error as serde::de::Error>::custom(error);
        let mut built = Self::new(record.name, record.level).map_err(fail)?;
        for (name, value) in record.parameters {
            built = built.with_parameter(name, value).map_err(fail)?;
        }
        for (role, reference) in record.roles {
            built = built.with_role(role, reference).map_err(fail)?;
        }
        for (toolset, entries) in record.overrides {
            for (name, value) in entries {
                built = built.with_override(toolset.clone(), name, value).map_err(fail)?;
            }
        }
        for name in record.toolsets {
            built = built.with_toolset(name).map_err(fail)?;
        }
        Ok(built)
    }
}

/// Checks one parameter or override entry: the name is not empty and the value does not look like a secret. The error
/// names the parameter and never carries the value.
fn check_entry(name: &str, value: &Value, detector: &dyn SecretDetector) -> ToolsetsResult<()> {
    if name.is_empty() {
        return Err(ToolsetsError::InvalidContext {
            name: name.to_owned(),
            reason: "the parameter name is empty",
        });
    }
    if value_looks_like_secret(value, detector) {
        return Err(ToolsetsError::InvalidContext {
            name: name.to_owned(),
            reason: "the value looks like a secret: a context holds references and parameters, never a secret",
        });
    }
    Ok(())
}

/// Tells whether a JSON value holds, at any depth in its strings, a text that looks like a secret.
pub(in crate::toolsets) fn value_looks_like_secret(value: &Value, detector: &dyn SecretDetector) -> bool {
    match value {
        Value::String(text) => detector.looks_like_secret(text),
        Value::Array(items) => items.iter().any(|item| value_looks_like_secret(item, detector)),
        Value::Object(entries) => entries
            .values()
            .any(|item| value_looks_like_secret(item, detector)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use std::sync::Arc;

    use super::{ContextLevel, ToolsetContext};
    use crate::secret::{DefaultSecretDetector, SecretDetector};
    use crate::toolsets::ToolsetsError;

    /// A host detector that only knows the prefix `tok_`.
    struct TokDetector;

    impl SecretDetector for TokDetector {
        fn looks_like_secret(&self, text: &str) -> bool {
            text.starts_with("tok_")
        }
    }

    /// The defaults of one toolset parameter, in the form `resolve` takes them.
    fn default_of(toolset: &str, name: &str, value: Value) -> (String, String, Value) {
        (toolset.to_owned(), name.to_owned(), value)
    }

    fn value_of(resolved: &super::ResolvedContext, toolset: &str, name: &str) -> Option<Value> {
        resolved
            .toolsets()
            .get(toolset)
            .and_then(|parameters| parameters.get(name))
            .cloned()
    }

    // Scenario: le remplacement l'emporte sur le contexte, qui l'emporte sur le défaut
    #[test]
    fn override_beats_context_beats_default() {
        let defaults = || vec![default_of("tool", "limit", json!(5))];

        let with_all = ToolsetContext::new("ctx".to_owned(), ContextLevel::Shared)
            .expect("a named context builds")
            .with_parameter("limit".to_owned(), json!(7))
            .expect("a plain value is accepted")
            .with_override("tool".to_owned(), "limit".to_owned(), json!(9))
            .expect("a plain override is accepted");
        let resolved_all = with_all.resolve(defaults()).expect("the context resolves");
        assert_eq!(
            value_of(&resolved_all, "tool", "limit"),
            Some(json!(9)),
            "the override wins for that toolset"
        );

        let without_override = ToolsetContext::new("ctx".to_owned(), ContextLevel::Shared)
            .expect("a named context builds")
            .with_parameter("limit".to_owned(), json!(7))
            .expect("a plain value is accepted");
        let resolved_override = without_override
            .resolve(defaults())
            .expect("the context resolves");
        assert_eq!(
            value_of(&resolved_override, "tool", "limit"),
            Some(json!(7)),
            "without the override, the context parameter wins over the default"
        );

        let without_either =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::Shared).expect("a named context builds");
        let resolved_either = without_either.resolve(defaults()).expect("the context resolves");
        assert_eq!(
            value_of(&resolved_either, "tool", "limit"),
            Some(json!(5)),
            "without either, the default of the toolset is used"
        );
    }

    // Scenario: seuls les noms de rôles sortent
    #[test]
    fn only_role_names_come_out() {
        let context = ToolsetContext::new("ctx".to_owned(), ContextLevel::User)
            .expect("a named context builds")
            .with_role("k8s".to_owned(), "prod-k8s".to_owned())
            .expect("a role binding is accepted");
        let resolved = context.resolve(Vec::new()).expect("the context resolves");
        assert_eq!(
            resolved.roles(),
            ["k8s".to_owned()].as_slice(),
            "the resolved context lists the role name"
        );
        let text = format!("{resolved:?}");
        assert!(
            !text.contains("prod-k8s"),
            "the reference of the role must never come out: {text}"
        );
        let serialized = serde_json::to_string(&resolved).expect("a resolved context serializes");
        assert!(
            !serialized.contains("prod-k8s"),
            "the serialized resolved context must not carry the reference: {serialized}"
        );
    }

    // Scenario: valeur ressemblant à un secret refusée
    #[test]
    fn secret_like_value_refused() {
        let result = ToolsetContext::new("ctx".to_owned(), ContextLevel::User)
            .expect("a named context builds")
            .with_parameter("api_key".to_owned(), json!("sk-abcdef"));
        match result {
            Err(error @ ToolsetsError::InvalidContext { .. }) => {
                let text = error.to_string();
                assert!(
                    text.contains("api_key"),
                    "the message names the parameter: {text}"
                );
                assert!(
                    !text.contains("sk-abcdef"),
                    "the message never carries the value: {text}"
                );
            }
            other => panic!("a secret-like value must fail with InvalidContext, got {other:?}"),
        }
    }

    // Scenario: la copie résolue est indépendante
    #[test]
    fn resolved_copy_is_independent() {
        let context = ToolsetContext::new("ctx".to_owned(), ContextLevel::Session)
            .expect("a named context builds")
            .with_parameter("region".to_owned(), json!("eu"))
            .expect("a plain value is accepted");
        let mut first = context.resolve(Vec::new()).expect("the context resolves");
        let _previous = first.shared.insert("region".to_owned(), json!("modified"));
        let second = context.resolve(Vec::new()).expect("the context resolves again");
        assert_eq!(
            second.shared().get("region"),
            Some(&json!("eu")),
            "a second resolution still returns the original value"
        );
    }

    #[test]
    fn empty_names_refused() {
        assert!(
            matches!(
                ToolsetContext::new(String::new(), ContextLevel::User),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "an empty context name is refused"
        );
        let context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        assert!(
            matches!(
                context.clone().with_parameter(String::new(), json!("eu")),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "an empty parameter name is refused"
        );
        assert!(
            matches!(
                context.clone().with_role(String::new(), "prod-k8s".to_owned()),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "an empty role name is refused"
        );
        assert!(
            matches!(
                context.with_override("tool".to_owned(), String::new(), json!(1)),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "an empty override parameter name is refused"
        );
    }

    #[test]
    fn credentials_in_url_and_bearer_refused_even_nested() {
        let context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        assert!(
            matches!(
                context
                    .clone()
                    .with_parameter("endpoint".to_owned(), json!("https://user:pw@host/v1")),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "credentials in clear in a URL are refused"
        );
        assert!(
            matches!(
                context.with_parameter(
                    "headers".to_owned(),
                    json!(["ok", { "auth": "Bearer abcdefghijklmnop0123" }])
                ),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "a bearer token nested in an array and an object is refused"
        );
    }

    #[test]
    fn defaults_are_checked_too() {
        let context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        assert!(
            matches!(
                context.resolve(vec![default_of("tool", "token", json!("SK-abc"))]),
                Err(ToolsetsError::InvalidContext { .. })
            ),
            "a default value that looks like a secret is refused"
        );
    }

    // Must: a role reference that looks like a secret is refused, like a parameter value.
    #[test]
    fn secret_like_role_reference_refused() {
        let context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        match context.with_role("k8s".to_owned(), "https://user:pw@cluster.example/".to_owned()) {
            Err(error @ ToolsetsError::InvalidContext { .. }) => {
                let text = error.to_string();
                assert!(text.contains("k8s"), "the message names the role: {text}");
                assert!(
                    !text.contains("pw@"),
                    "the message never carries the reference: {text}"
                );
            }
            other => panic!("a secret-like role reference must fail with InvalidContext, got {other:?}"),
        }
    }

    // Must: two defaults for the same (toolset, parameter) are refused, never settled silently.
    #[test]
    fn duplicate_default_refused() {
        let context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        let result = context.resolve(vec![
            default_of("tool", "limit", json!(5)),
            default_of("tool", "limit", json!(6)),
        ]);
        assert!(
            matches!(result, Err(ToolsetsError::InvalidContext { .. })),
            "a duplicated default must fail with InvalidContext"
        );
    }

    #[test]
    fn defaults_of_distinct_toolsets_are_not_duplicates() {
        let context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        let result = context.resolve(vec![
            default_of("tool", "limit", json!(5)),
            default_of("other", "limit", json!(6)),
        ]);
        assert!(
            result.is_ok(),
            "the same parameter name in two toolsets is not a duplicate"
        );
    }

    #[test]
    fn serialization_round_trip_is_identical() {
        let context = ToolsetContext::new("ctx".to_owned(), ContextLevel::Shared)
            .expect("a named context builds")
            .with_parameter("region".to_owned(), json!("eu"))
            .expect("a plain value is accepted")
            .with_role("k8s".to_owned(), "prod-k8s".to_owned())
            .expect("a role binding is accepted")
            .with_override("tool".to_owned(), "limit".to_owned(), json!(9))
            .expect("a plain override is accepted")
            .with_toolset("tool".to_owned())
            .expect("a toolset name is accepted");
        let text = serde_json::to_string(&context).expect("a context serializes");
        let back: ToolsetContext = serde_json::from_str(&text).expect("a context deserializes");
        assert_eq!(back, context, "the round trip must be identical");
        assert_eq!(
            back.toolset_names(),
            ["tool".to_owned()].as_slice(),
            "a non-empty list is written and read back"
        );
    }

    // Scenario: le niveau partagé fait l'aller-retour et l'ancien nom est relu
    #[test]
    fn shared_level_round_trips_and_the_old_name_is_read() {
        let built =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::Shared).expect("a named context builds");
        let text = serde_json::to_string(&built).expect("a context serializes");
        assert!(
            text.contains(r#""level":"shared""#),
            "the shared level must be written `shared`: {text}"
        );
        assert!(
            !text.contains("project"),
            "the old 0.1 name must never be written: {text}"
        );
        let back: ToolsetContext = serde_json::from_str(&text).expect("a context deserializes");
        assert_eq!(back, built, "the round trip must be identical, level included");
        let old: ToolsetContext = serde_json::from_str(
            r#"{"name":"ctx","level":"project","parameters":{},"roles":{},"overrides":{}}"#,
        )
        .expect("the 0.1 name `project` must still be read");
        assert_eq!(old, built, "the old name must be read as Shared");
    }

    #[test]
    fn deserialization_refuses_a_secret() {
        let text =
            r#"{"name":"ctx","level":"user","parameters":{"api_key":"sk-abcdef"},"roles":{},"overrides":{}}"#;
        assert!(
            serde_json::from_str::<ToolsetContext>(text).is_err(),
            "a secret-like value must fail to deserialize"
        );
    }

    // Scenario: la liste de toolsets garde l'ordre et refuse les doublons
    #[test]
    fn toolset_list_keeps_the_order_and_refuses_duplicates() {
        let context = ToolsetContext::new("ctx".to_owned(), ContextLevel::Session)
            .expect("a named context builds")
            .with_toolset("b".to_owned())
            .expect("a first toolset name is accepted")
            .with_toolset("a".to_owned())
            .expect("a second toolset name is accepted")
            .with_toolset("b".to_owned())
            .expect("an already listed name is not an error");
        assert_eq!(
            context.toolset_names(),
            ["b".to_owned(), "a".to_owned()].as_slice(),
            "the list keeps the order of the additions, without the duplicate"
        );
        let resolved = context
            .resolve(Vec::<(String, String, Value)>::new())
            .expect("the context resolves");
        assert_eq!(
            resolved.toolset_names(),
            ["b".to_owned(), "a".to_owned()].as_slice(),
            "the resolved copy carries the same list"
        );
    }

    // Scenario: un nom de toolset vide est refusé
    #[test]
    fn empty_or_blank_toolset_name_refused() {
        let base =
            || ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("a named context builds");
        for name in ["", "  "] {
            match base().with_toolset(name.to_owned()) {
                Err(ToolsetsError::InvalidContext { .. }) => {}
                other => panic!("the toolset name {name:?} must fail with InvalidContext, got {other:?}"),
            }
        }
        assert!(
            base()
                .with_toolset(" ".to_owned())
                .err()
                .is_some_and(|_error| base().toolset_names().is_empty()),
            "the refused names leave the list empty"
        );
    }

    // Scenario: un ancien contexte sans liste se relit
    #[test]
    fn old_context_without_the_toolsets_key_reads_empty_and_writes_none() {
        let old: ToolsetContext = serde_json::from_str(
            r#"{"name":"ctx","level":"shared","parameters":{},"roles":{},"overrides":{}}"#,
        )
        .expect("a 0.3 context without the `toolsets` key reads");
        assert!(
            old.toolset_names().is_empty(),
            "an old context reads with an empty toolset list"
        );
        let text = serde_json::to_string(&old).expect("the context is rewritten");
        assert!(
            !text.contains(r#""toolsets""#),
            "an empty list is not written: {text}"
        );
    }

    // Must: a context without toolsets presents none to the session (agent-sessions#DEC-16).
    #[test]
    fn a_context_without_toolsets_presents_none() {
        let context = ToolsetContext::new("ctx".to_owned(), ContextLevel::Session).expect("a context builds");
        let resolved = context
            .resolve(Vec::<(String, String, Value)>::new())
            .expect("the context resolves");
        assert!(
            resolved.toolset_names().is_empty(),
            "a context without a toolset presents no toolset"
        );
    }

    // Scenario: un détecteur de l'hôte juge paramètres, rôles et surcharges
    #[test]
    fn host_detector_judges_parameters_roles_and_overrides() {
        let base = || {
            ToolsetContext::new("ctx".to_owned(), ContextLevel::User)
                .expect("a named context builds")
                .with_secret_detector(Arc::new(TokDetector))
        };
        let refused = |result: Result<ToolsetContext, ToolsetsError>, what: &str| {
            assert!(
                matches!(result, Err(ToolsetsError::InvalidContext { .. })),
                "the host detector must refuse tok_ in {what}"
            );
        };
        refused(
            base().with_parameter("p".to_owned(), json!("tok_abc")),
            "a parameter",
        );
        refused(base().with_role("r".to_owned(), "tok_abc".to_owned()), "a role");
        refused(
            base().with_override("t".to_owned(), "p".to_owned(), json!("tok_abc")),
            "an override",
        );
        let accepted = base()
            .with_parameter("p".to_owned(), json!("sk-abc"))
            .expect("the host detector replaces the default: sk- is accepted")
            .with_role("r".to_owned(), "sk-abc".to_owned())
            .expect("sk- is accepted as a role reference")
            .with_override("t".to_owned(), "p".to_owned(), json!("sk-abc"))
            .expect("sk- is accepted as an override");
        let resolve_refused = base().resolve([("t".to_owned(), "d".to_owned(), json!("tok_abc"))]);
        assert!(
            resolve_refused.is_err(),
            "resolve judges the defaults with the host detector"
        );
        assert!(
            accepted.check(&TokDetector),
            "check agrees with the host detector"
        );
        assert!(
            !accepted.check(&DefaultSecretDetector),
            "check with the default refuses sk-"
        );
        let text = r#"{"name":"ctx","level":"user","parameters":{"p":"tok_abc"},"roles":{},"overrides":{}}"#;
        let loaded: ToolsetContext =
            serde_json::from_str(text).expect("deserialization applies the default detector");
        assert!(
            !loaded.check(&TokDetector),
            "check with the host detector refuses a loaded tok_"
        );
        assert!(
            loaded.check(&DefaultSecretDetector),
            "check with the default accepts tok_"
        );
        let json_text = serde_json::to_string(&accepted).expect("a context serializes");
        assert!(
            !json_text.contains("detector"),
            "the detector does not appear in the serialized form"
        );
        assert!(
            !format!("{accepted:?}").contains("detector"),
            "the detector does not appear in Debug"
        );
        let plain = ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("builds");
        assert_eq!(
            accepted
                .clone()
                .with_secret_detector(Arc::new(DefaultSecretDetector)),
            accepted,
            "the detector does not take part in equality"
        );
        assert_ne!(accepted, plain, "contents still differ");
    }

    // Scenario: un détecteur de l'hôte juge paramètres, rôles et surcharges (branches de check)
    #[test]
    fn check_judges_each_branch_alone_and_after_deserialization() {
        let plain = || ToolsetContext::new("ctx".to_owned(), ContextLevel::User).expect("builds");
        let only_role = plain()
            .with_role("r".to_owned(), "tok_abc".to_owned())
            .expect("the default accepts tok_");
        assert!(
            !only_role.check(&TokDetector),
            "check refuses a suspect role alone"
        );
        let only_override = plain()
            .with_override(
                "t".to_owned(),
                "p".to_owned(),
                json!({ "a": [{ "b": "tok_abc" }] }),
            )
            .expect("the default accepts tok_");
        assert!(
            !only_override.check(&TokDetector),
            "check refuses a nested suspect override alone"
        );
        let only_parameter = plain()
            .with_parameter("p".to_owned(), json!("tok_abc"))
            .expect("the default accepts tok_");
        assert!(
            !only_parameter.check(&TokDetector),
            "check refuses a suspect parameter alone"
        );
        assert!(plain().check(&TokDetector), "an empty context is clean");
        let role_json =
            r#"{"name":"c","level":"user","parameters":{},"roles":{"r":"tok_abc"},"overrides":{}}"#;
        let override_json =
            r#"{"name":"c","level":"user","parameters":{},"roles":{},"overrides":{"t":{"p":"tok_abc"}}}"#;
        for text in [role_json, override_json] {
            let loaded: ToolsetContext = serde_json::from_str(text).expect("the default accepts tok_");
            assert!(
                !loaded.check(&TokDetector),
                "check refuses the loaded entry: {text}"
            );
            assert!(
                loaded.check(&DefaultSecretDetector),
                "the default accepts it: {text}"
            );
        }
    }
}
