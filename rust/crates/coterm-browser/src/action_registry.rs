//! The single native browser action registry.
//!
//! `action-schemas.json` is generated from the original Zod registry by
//! `tools/export-browser-action-schemas.mjs`. The generator is a development
//! oracle only; Coterm's desktop process reads the checked-in JSON and never
//! loads the TypeScript registry or dispatches an arbitrary Node function.

use std::{
    collections::BTreeSet,
    sync::{Arc, LazyLock},
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::{BrowserActionErrorCode, BrowserServiceError};

pub const BROWSER_BATCH_MAX_STEPS: usize = 20;
pub const BROWSER_BATCH_TIMEOUT_MS: u64 = 300_000;
pub const BROWSER_BATCH_STEP_RESULT_MAX_CHARS: usize = 8_192;
pub const BROWSER_BATCH_STEP_ERROR_MAX_CHARS: usize = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BrowserActionTransport {
    Http,
    Mcp,
    Ipc,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserActionTier {
    Core,
    P0,
    P1,
}

impl BrowserActionTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::P0 => "p0",
            Self::P1 => "p1",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserMutability {
    Read,
    Mutation,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BrowserApproval {
    None,
    PerRequest,
}

impl BrowserApproval {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PerRequest => "per-request",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserActionDefinition {
    pub id: String,
    pub http_name: String,
    pub mcp_name: String,
    pub description: String,
    pub schema: Value,
    #[serde(rename = "inputSchema")]
    validation_schema: Value,
    pub mutability: BrowserMutability,
    pub risk: u8,
    pub approval: BrowserApproval,
    pub timeout_ms: u64,
    pub tier: BrowserActionTier,
    #[serde(default)]
    pub composite: Option<String>,
}

impl BrowserActionDefinition {
    pub fn name(&self, transport: BrowserActionTransport) -> &str {
        match transport {
            BrowserActionTransport::Mcp => &self.mcp_name,
            BrowserActionTransport::Http | BrowserActionTransport::Ipc => &self.http_name,
        }
    }

    pub fn input_schema(&self) -> &Value {
        &self.schema
    }

    pub fn validation_schema(&self) -> &Value {
        &self.validation_schema
    }

    pub fn is_batch(&self) -> bool {
        self.composite.as_deref() == Some("batch")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionContract {
    version: u8,
    locator_strategies: Vec<String>,
    actions: Vec<BrowserActionDefinition>,
}

static CONTRACT: LazyLock<ActionContract> = LazyLock::new(|| {
    let contract: ActionContract = serde_json::from_str(include_str!("action-schemas.json"))
        .expect("checked-in browser action contract must be valid");
    assert_eq!(contract.version, 1);
    contract
});

pub fn browser_action_registry() -> &'static [BrowserActionDefinition] {
    &CONTRACT.actions
}

pub fn browser_locator_strategies() -> &'static [String] {
    &CONTRACT.locator_strategies
}

pub fn find_browser_action(
    name: &str,
    transport: BrowserActionTransport,
) -> Option<&'static BrowserActionDefinition> {
    browser_action_registry()
        .iter()
        .find(|definition| definition.name(transport) == name)
}

/// Only the already-validated action ID and input cross the process boundary.
/// There is deliberately no evaluate-Node, import-module, or executable field.
#[async_trait]
pub trait BrowserRuntimeTransport: Send + Sync + 'static {
    async fn execute(
        &self,
        action: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError>;
}

/// Implemented by the Agent API/WebSocket host so browser mutations share the
/// client's browser bucket instead of creating another independent rate limit.
pub trait BrowserMutationQuota: Send + Sync + 'static {
    fn consume_mutation(&self) -> Result<(), BrowserServiceError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserFeatureGates {
    /// The Rust build does not start the optional browser automatically.
    pub runtime_enabled: bool,
    /// Original product defaults; these are separate from `runtime_enabled`.
    pub p0: bool,
    pub p1: bool,
}

impl Default for BrowserFeatureGates {
    fn default() -> Self {
        Self {
            runtime_enabled: false,
            p0: true,
            p1: true,
        }
    }
}

type FeatureProvider = Arc<dyn Fn() -> BrowserFeatureGates + Send + Sync>;

pub struct BrowserDispatcher {
    transport: Arc<dyn BrowserRuntimeTransport>,
    feature_gates: BrowserFeatureGates,
    live_feature_gates: Option<FeatureProvider>,
    mutation_quota: Option<Arc<dyn BrowserMutationQuota>>,
}

impl BrowserDispatcher {
    pub fn new(transport: Arc<dyn BrowserRuntimeTransport>) -> Self {
        Self {
            transport,
            feature_gates: BrowserFeatureGates::default(),
            live_feature_gates: None,
            mutation_quota: None,
        }
    }

    #[must_use]
    pub fn with_feature_gates(mut self, gates: BrowserFeatureGates) -> Self {
        self.feature_gates = gates;
        self
    }

    #[must_use]
    pub fn with_live_feature_gates(
        mut self,
        provider: impl Fn() -> BrowserFeatureGates + Send + Sync + 'static,
    ) -> Self {
        self.live_feature_gates = Some(Arc::new(provider));
        self
    }

    #[must_use]
    pub fn with_mutation_quota(mut self, quota: Arc<dyn BrowserMutationQuota>) -> Self {
        self.mutation_quota = Some(quota);
        self
    }

    fn gates(&self) -> BrowserFeatureGates {
        self.live_feature_gates
            .as_ref()
            .map_or(self.feature_gates, |provider| provider())
    }

    fn check_feature_gate(
        &self,
        definition: &BrowserActionDefinition,
    ) -> Result<(), BrowserServiceError> {
        let gates = self.gates();
        if !gates.runtime_enabled {
            return Err(BrowserServiceError::policy_denied(
                "Browser runtime is disabled.",
            ));
        }
        let enabled = match definition.tier {
            BrowserActionTier::Core => true,
            BrowserActionTier::P0 => gates.p0,
            BrowserActionTier::P1 => gates.p1,
        };
        if enabled {
            Ok(())
        } else {
            Err(BrowserServiceError::policy_denied(format!(
                "Browser superpowers ({}) are disabled in Settings.",
                definition.tier.as_str().to_uppercase()
            )))
        }
    }

    pub fn validate_input(
        &self,
        definition: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        let mut input = if input.is_null() {
            Value::Object(Map::new())
        } else {
            input
        };
        apply_defaults(definition.validation_schema(), &mut input);
        validate_schema_value(definition.validation_schema(), &input).map_err(|message| {
            BrowserServiceError::new(BrowserActionErrorCode::InvalidInput, message)
        })?;
        normalize_zod_objects(definition.validation_schema(), &mut input);
        validate_refinements(definition, &input).map_err(|message| {
            BrowserServiceError::new(BrowserActionErrorCode::InvalidInput, message)
        })?;
        Ok(input)
    }

    fn consume_mutation(
        &self,
        definition: &BrowserActionDefinition,
        transport: BrowserActionTransport,
    ) -> Result<(), BrowserServiceError> {
        if definition.mutability == BrowserMutability::Mutation
            && transport != BrowserActionTransport::Ipc
            && let Some(quota) = &self.mutation_quota
        {
            quota.consume_mutation()?;
        }
        Ok(())
    }

    pub async fn dispatch(
        &self,
        name: &str,
        input: Value,
        transport: BrowserActionTransport,
    ) -> Result<Value, BrowserServiceError> {
        let definition = find_browser_action(name, transport).ok_or_else(|| {
            BrowserServiceError::new(
                BrowserActionErrorCode::InvalidInput,
                format!("Unsupported browser action: {name}"),
            )
        })?;
        self.check_feature_gate(definition)?;
        let input = self.validate_input(definition, input)?;
        if definition.is_batch() {
            // Both HTTP and MCP skip the composite's top-level quota slot;
            // every mutation step consumes the shared browser bucket below.
            let deadline =
                tokio::time::Instant::now() + Duration::from_millis(BROWSER_BATCH_TIMEOUT_MS);
            return tokio::time::timeout_at(deadline, self.run_batch(input, transport, deadline))
                .await
                .map_err(|_| {
                    BrowserServiceError::new(
                        BrowserActionErrorCode::Timeout,
                        "Browser action page.batch exceeded its 300000ms budget.",
                    )
                })?;
        }
        self.consume_mutation(definition, transport)?;
        self.invoke_with_timeout(definition, input).await
    }

    async fn invoke_with_timeout(
        &self,
        definition: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        tokio::time::timeout(
            Duration::from_millis(definition.timeout_ms),
            self.transport.execute(definition, input),
        )
        .await
        .map_err(|_| {
            BrowserServiceError::new(
                BrowserActionErrorCode::Timeout,
                format!(
                    "Browser action {} exceeded its {}ms budget.",
                    definition.id, definition.timeout_ms
                ),
            )
        })?
    }

    async fn run_batch(
        &self,
        input: Value,
        transport: BrowserActionTransport,
        deadline: tokio::time::Instant,
    ) -> Result<Value, BrowserServiceError> {
        let steps = input["steps"].as_array().cloned().unwrap_or_default();
        let stop_on_error = input["stopOnError"].as_bool().unwrap_or(true);
        let last_index = steps.len().saturating_sub(1);
        let mut outcomes = Vec::with_capacity(steps.len());
        let mut risk = 0_u8;
        let mut stopped_early = false;

        for (index, step) in steps.iter().enumerate() {
            let action_name = step["action"].as_str().unwrap_or_default();
            if tokio::time::Instant::now() >= deadline {
                outcomes.push(step_error(
                    index,
                    action_name,
                    BrowserServiceError::new(
                        BrowserActionErrorCode::Timeout,
                        "The batch time budget ran out before this step ran; no further steps were started.",
                    ),
                ));
            } else {
                let outcome = match find_browser_action(action_name, transport) {
                    None => step_error(
                        index,
                        action_name,
                        BrowserServiceError::new(
                            BrowserActionErrorCode::InvalidInput,
                            format!("Unknown {transport:?} browser action: {action_name}"),
                        ),
                    ),
                    Some(definition) if definition.is_batch() => step_error(
                        index,
                        action_name,
                        BrowserServiceError::policy_denied("Nested batch is not allowed."),
                    ),
                    Some(definition) => {
                        risk = risk.max(definition.risk);
                        let parsed = self
                            .check_feature_gate(definition)
                            .and_then(|()| self.validate_input(definition, step["input"].clone()))
                            .and_then(|input| {
                                self.consume_mutation(definition, transport)?;
                                Ok(input)
                            });
                        match parsed {
                            Err(error) => step_error(index, action_name, error),
                            Ok(_input) if tokio::time::Instant::now() >= deadline => step_error(
                                index,
                                action_name,
                                BrowserServiceError::new(
                                    BrowserActionErrorCode::Timeout,
                                    "The batch time budget ran out before this step ran; no further steps were started.",
                                ),
                            ),
                            Ok(input) => match self.invoke_with_timeout(definition, input).await {
                                Ok(result) => cap_step_result(index, definition, &result),
                                Err(error) => step_error(index, action_name, error),
                            },
                        }
                    }
                };
                outcomes.push(outcome);
            }
            let failed = outcomes
                .last()
                .is_some_and(|outcome| outcome["ok"] != Value::Bool(true));
            let timed_out =
                outcomes.last().and_then(|outcome| outcome["code"].as_str()) == Some("timeout");
            if failed && index < last_index && (stop_on_error || timed_out) {
                stopped_early = true;
                break;
            }
        }
        let ok = !stopped_early
            && outcomes
                .iter()
                .all(|outcome| outcome["ok"] == Value::Bool(true));
        Ok(serde_json::json!({
            "kind": "batch",
            "ok": ok,
            "steps": outcomes,
            "stoppedEarly": stopped_early,
            "stopOnError": stop_on_error,
            "risk": risk,
        }))
    }
}

fn step_error(index: usize, action_id: &str, error: BrowserServiceError) -> Value {
    serde_json::json!({
        "index": index,
        "actionId": action_id,
        "ok": false,
        "code": error.code,
        "error": truncate_utf16(&error.message, BROWSER_BATCH_STEP_ERROR_MAX_CHARS),
    })
}

fn cap_step_result(index: usize, definition: &BrowserActionDefinition, result: &Value) -> Value {
    let result = if result.is_null() {
        Value::Null
    } else {
        result.clone()
    };
    let serialized = serde_json::to_string(&result).unwrap_or_default();
    let serialized_chars = serialized.encode_utf16().count();
    if serialized_chars <= BROWSER_BATCH_STEP_RESULT_MAX_CHARS {
        serde_json::json!({
            "index": index,
            "actionId": definition.id,
            "ok": true,
            "result": result,
        })
    } else {
        serde_json::json!({
            "index": index,
            "actionId": definition.id,
            "ok": true,
            "resultTruncated": true,
            "result": {
                "truncated": true,
                "serializedChars": serialized_chars,
                "limit": BROWSER_BATCH_STEP_RESULT_MAX_CHARS,
            },
        })
    }
}

fn truncate_utf16(mut input: &str, limit: usize) -> String {
    if input.encode_utf16().count() <= limit {
        return input.to_owned();
    }
    let boundary = input
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(input.len()))
        .take_while(|index| input[..*index].encode_utf16().count() <= limit)
        .last()
        .unwrap_or(0);
    input = &input[..boundary];
    input.to_owned()
}

fn apply_defaults(schema: &Value, input: &mut Value) {
    if let Some(properties) = schema["properties"].as_object()
        && let Some(object) = input.as_object_mut()
    {
        for (name, property_schema) in properties {
            if !object.contains_key(name)
                && let Some(default) = property_schema.get("default")
            {
                object.insert(name.clone(), default.clone());
            }
            if let Some(value) = object.get_mut(name) {
                apply_defaults(property_schema, value);
            }
        }
    }
    // The chosen union arm is normalized below, after discriminant validation.
    if let Some(items) = input.as_array_mut() {
        for item in items {
            apply_defaults(&schema["items"], item);
        }
    }
}

/// Zod object schemas strip undeclared keys unless they explicitly opt into
/// strict mode. Generated JSON Schema exposes that strictness as
/// `additionalProperties:false`, but stripping the other objects must be done
/// explicitly here. Select a union discriminant before stripping its arm.
fn normalize_zod_objects(schema: &Value, input: &mut Value) {
    if let Some(object) = input.as_object_mut()
        && let Some(properties) = schema["properties"].as_object()
    {
        if schema.get("additionalProperties").is_none() {
            object.retain(|name, _| properties.contains_key(name));
        }
        for (name, value) in object {
            if let Some(property_schema) = properties.get(name) {
                normalize_zod_objects(property_schema, value);
            }
        }
    }
    if let Some(items) = input.as_array_mut() {
        for item in items {
            normalize_zod_objects(&schema["items"], item);
        }
    }
    let alternatives = ["anyOf", "oneOf"]
        .into_iter()
        .find_map(|key| schema[key].as_array());
    if let Some(alternatives) = alternatives
        && let Some(selected) = alternatives
            .iter()
            .find(|alternative| validate_schema_value(alternative, input).is_ok())
    {
        normalize_zod_objects(selected, input);
    }
}

/// The generated registry deliberately uses a bounded JSON-Schema subset.
/// Unsupported validation keywords fail closed rather than becoming a silent
/// acceptance path if the TypeScript contract later gains a new operator.
fn validate_schema_value(schema: &Value, input: &Value) -> Result<(), String> {
    if schema.is_null() {
        return Ok(());
    }
    let schema_object = schema
        .as_object()
        .ok_or_else(|| "Invalid browser schema.".to_owned())?;
    let supported: BTreeSet<&str> = [
        "$schema",
        "type",
        "properties",
        "required",
        "additionalProperties",
        "anyOf",
        "oneOf",
        "items",
        "propertyNames",
        "enum",
        "const",
        "default",
        "minLength",
        "maxLength",
        "pattern",
        "format",
        "minItems",
        "maxItems",
        "minimum",
        "maximum",
        "exclusiveMinimum",
    ]
    .into_iter()
    .collect();
    if let Some(keyword) = schema_object
        .keys()
        .find(|key| !supported.contains(key.as_str()))
    {
        return Err(format!("Unsupported browser schema keyword: {keyword}"));
    }
    if let Some(expected) = schema.get("const")
        && input != expected
    {
        return Err("Input did not match its required value.".to_owned());
    }
    if let Some(expected) = schema["enum"].as_array()
        && !expected.contains(input)
    {
        return Err("Input must be one of the allowed values.".to_owned());
    }
    if let Some(kind) = schema["type"].as_str()
        && !json_type_matches(kind, input)
    {
        return Err(format!("Expected {kind}."));
    }
    if let Some(object) = input.as_object() {
        let properties = schema["properties"].as_object();
        for (name, value) in object {
            if let Some(property) = properties.and_then(|properties| properties.get(name)) {
                validate_schema_value(property, value)?;
            } else if schema["additionalProperties"] == Value::Bool(false) {
                return Err(format!("Unrecognized key: {name}"));
            }
        }
        for required in schema["required"].as_array().into_iter().flatten() {
            if let Some(name) = required.as_str()
                && !object.contains_key(name)
            {
                return Err(format!("Required field is missing: {name}"));
            }
        }
        if let Some(property_names) = schema.get("propertyNames") {
            for name in object.keys() {
                validate_schema_value(property_names, &Value::String(name.clone()))?;
            }
        }
    }
    if let Some(text) = input.as_str() {
        let length = text.encode_utf16().count();
        if schema["minLength"]
            .as_u64()
            .is_some_and(|min| length < min as usize)
            || schema["maxLength"]
                .as_u64()
                .is_some_and(|max| length > max as usize)
        {
            return Err("String length is outside its allowed range.".to_owned());
        }
        if let Some(pattern) = schema["pattern"].as_str() {
            // Zod delegates to JavaScript RegExp, where `\d` is ASCII-only.
            // The generated browser patterns contain no Unicode character
            // classes; disabling Unicode preserves `\d` and all ASCII ranges.
            let regex = regex::RegexBuilder::new(pattern)
                .unicode(false)
                .build()
                .map_err(|_| "Invalid browser schema pattern.".to_owned())?;
            if !regex.is_match(text) {
                return Err("String format is invalid.".to_owned());
            }
        }
        if schema["format"].as_str() == Some("uri") && Url::parse(text).is_err() {
            return Err("Invalid URL.".to_owned());
        }
    }
    if let Some(items) = input.as_array() {
        let length = items.len();
        if schema["minItems"]
            .as_u64()
            .is_some_and(|min| length < min as usize)
            || schema["maxItems"]
                .as_u64()
                .is_some_and(|max| length > max as usize)
        {
            return Err("Array length is outside its allowed range.".to_owned());
        }
        for item in items {
            validate_schema_value(&schema["items"], item)?;
        }
    }
    if let Some(number) = input.as_f64()
        && (!number.is_finite()
            || schema["minimum"].as_f64().is_some_and(|min| number < min)
            || schema["maximum"].as_f64().is_some_and(|max| number > max)
            || schema["exclusiveMinimum"]
                .as_f64()
                .is_some_and(|min| number <= min))
    {
        return Err("Number is outside its allowed range.".to_owned());
    }
    if let Some(alternatives) = schema["anyOf"].as_array() {
        let matched = alternatives
            .iter()
            .filter(|alternative| validate_schema_value(alternative, input).is_ok())
            .count();
        if matched == 0 {
            return Err("No allowable alternative matched.".to_owned());
        }
    }
    if let Some(alternatives) = schema["oneOf"].as_array() {
        let matched = alternatives
            .iter()
            .filter(|alternative| validate_schema_value(alternative, input).is_ok())
            .count();
        if matched != 1 {
            return Err("Exactly one allowable alternative must match.".to_owned());
        }
    }
    Ok(())
}

fn json_type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "number" => value.is_number(),
        _ => false,
    }
}

fn validate_refinements(definition: &BrowserActionDefinition, input: &Value) -> Result<(), String> {
    let either_secret = |object: &Map<String, Value>| {
        (object.contains_key("value") && !object["value"].is_null())
            != (object.contains_key("secretRef") && !object["secretRef"].is_null())
    };
    match definition.id.as_str() {
        "page.fill" if !either_secret(input.as_object().expect("validated object")) => {
            Err("Provide value or secretRef, not both.".to_owned())
        }
        "page.batchFill"
            if input["fields"]
                .as_array()
                .expect("validated fields")
                .iter()
                .any(|field| !either_secret(field.as_object().expect("validated object"))) =>
        {
            Err("Provide value or secretRef, not both.".to_owned())
        }
        "page.scroll" if input["deltaX"] == 0 && input["deltaY"] == 0 => {
            Err("Provide a non-zero deltaX or deltaY.".to_owned())
        }
        // These refinements exist in the source registry but are not expressible
        // in the JSON emitted by the current Zod JSON-schema conversion.
        "page.fetchToMarkdown"
            if !matches!(
                Url::parse(input["url"].as_str().expect("validated URL"))
                    .expect("validated URL")
                    .scheme(),
                "http" | "https"
            ) =>
        {
            Err("Invalid URL protocol; expected HTTP or HTTPS.".to_owned())
        }
        "artifact.related" if input.get("url").is_none() && input.get("pageId").is_none() => {
            Err("Provide url or pageId.".to_owned())
        }
        "page.waitFor" => match input["condition"].as_str().unwrap_or_default() {
            "appear" | "disappear" if input.get("target").is_none() => {
                Err("condition appear/disappear requires target.".to_owned())
            }
            "text" if input.get("text").is_none() => {
                Err("condition text requires text.".to_owned())
            }
            "url" if input.get("url").is_none() => Err("condition url requires url.".to_owned()),
            _ => Ok(()),
        },
        "page.assert" => match input["kind"].as_str().unwrap_or_default() {
            "visible" | "value" if input.get("target").is_none() => {
                Err(format!("kind {} requires target.", input["kind"]))
            }
            "text" if input.get("text").is_none() => Err("kind text requires text.".to_owned()),
            "url" if input.get("url").is_none() => Err("kind url requires url.".to_owned()),
            "value" if input.get("expected").is_none() => {
                Err("kind value requires expected.".to_owned())
            }
            _ => Ok(()),
        },
        "page.screenshot" | "page.elementScreenshot"
            if input.get("quality").is_some() && input["format"] != "jpeg" =>
        {
            Err("quality applies to jpeg screenshots only.".to_owned())
        }
        "page.elementScreenshot" if input["target"]["strategy"] != "ref" => {
            Err("Element screenshots require a current snapshot ref.".to_owned())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_off_is_distinct_from_the_original_superpower_defaults() {
        let gates = BrowserFeatureGates::default();
        assert!(!gates.runtime_enabled);
        assert!(gates.p0 && gates.p1);
        assert_eq!(
            serde_json::to_value(gates).unwrap(),
            serde_json::json!({
                "runtimeEnabled": false,
                "p0": true,
                "p1": true,
            })
        );
    }

    #[test]
    fn utf16_limits_do_not_split_emoji_or_use_byte_lengths() {
        assert_eq!(truncate_utf16("aa😀b", 3), "aa");
        assert_eq!(truncate_utf16("aa😀b", 4), "aa😀");
    }
}
