use super::*;

const MAX_FIXTURE_BYTES: usize = 4 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 32;
const MAX_JSON_NODES: usize = 20_000;
const MAX_JSON_SEQUENCE_ITEMS: usize = 4_096;
const MAX_JSON_OBJECT_MEMBERS: usize = 1_024;
const MAX_JSON_KEY_BYTES: usize = 128;

pub(crate) fn decode_json<T: DeserializeOwned>(
    provider: KnownProvider,
    bytes: &[u8],
) -> ProviderResult<T> {
    decode_json_with_array_limits(provider, bytes, &[])
}

#[derive(Clone, Copy)]
pub(crate) struct JsonArrayLimit {
    path: &'static [&'static str],
    maximum: usize,
}

impl JsonArrayLimit {
    pub(crate) const fn new(path: &'static [&'static str], maximum: usize) -> Self {
        Self { path, maximum }
    }
}

pub(crate) fn decode_json_with_array_limits<T: DeserializeOwned>(
    provider: KnownProvider,
    bytes: &[u8],
    array_limits: &[JsonArrayLimit],
) -> ProviderResult<T> {
    if bytes.is_empty() || bytes.len() > MAX_FIXTURE_BYTES {
        return Err(ProviderFailure::invalid_payload(provider));
    }
    let mut duplicate_checker = serde_json::Deserializer::from_slice(bytes);
    let mut budget = JsonBudget::default();
    RejectDuplicateMembers {
        budget: &mut budget,
        depth: 0,
        path: Vec::new(),
        array_limits,
    }
    .deserialize(&mut duplicate_checker)
    .and_then(|_| duplicate_checker.end())
    .map_err(|_| ProviderFailure::invalid_payload(provider))?;
    serde_json::from_slice(bytes).map_err(|_| ProviderFailure::invalid_payload(provider))
}

#[derive(Default)]
struct JsonBudget {
    nodes: usize,
}

struct RejectDuplicateMembers<'a> {
    budget: &'a mut JsonBudget,
    depth: usize,
    path: Vec<String>,
    array_limits: &'a [JsonArrayLimit],
}

impl<'de> DeserializeSeed<'de> for RejectDuplicateMembers<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH {
            return Err(serde::de::Error::custom("JSON nesting limit exceeded"));
        }
        self.budget.nodes = self.budget.nodes.saturating_add(1);
        if self.budget.nodes > MAX_JSON_NODES {
            return Err(serde::de::Error::custom("JSON node limit exceeded"));
        }
        deserializer.deserialize_any(RejectDuplicateMembersVisitor {
            budget: self.budget,
            depth: self.depth,
            path: self.path,
            array_limits: self.array_limits,
        })
    }
}

struct RejectDuplicateMembersVisitor<'a> {
    budget: &'a mut JsonBudget,
    depth: usize,
    path: Vec<String>,
    array_limits: &'a [JsonArrayLimit],
}

impl<'de> Visitor<'de> for RejectDuplicateMembersVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON without duplicate object member names")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        RejectDuplicateMembers {
            budget: self.budget,
            depth: self.depth + 1,
            path: self.path,
            array_limits: self.array_limits,
        }
        .deserialize(deserializer)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let maximum = self
            .array_limits
            .iter()
            .filter(|limit| path_matches(&self.path, limit.path))
            .map(|limit| limit.maximum)
            .min()
            .unwrap_or(MAX_JSON_SEQUENCE_ITEMS)
            .min(MAX_JSON_SEQUENCE_ITEMS);
        for _ in 0..maximum {
            if sequence
                .next_element_seed(RejectDuplicateMembers {
                    budget: self.budget,
                    depth: self.depth + 1,
                    path: self.path.clone(),
                    array_limits: self.array_limits,
                })?
                .is_none()
            {
                return Ok(());
            }
        }
        if sequence.next_element_seed(RejectExcessElement)?.is_some() {
            unreachable!("the rejecting seed cannot produce an element")
        }
        Ok(())
    }

    fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut names = BTreeSet::new();
        let mut count = 0_usize;
        while let Some(name) = object.next_key::<String>()? {
            count += 1;
            if count > MAX_JSON_OBJECT_MEMBERS || name.len() > MAX_JSON_KEY_BYTES {
                return Err(serde::de::Error::custom("JSON object limit exceeded"));
            }
            if !names.insert(name.to_lowercase()) {
                return Err(serde::de::Error::custom("duplicate JSON object member"));
            }
            let mut child_path = self.path.clone();
            child_path.push(name);
            object.next_value_seed(RejectDuplicateMembers {
                budget: self.budget,
                depth: self.depth + 1,
                path: child_path,
                array_limits: self.array_limits,
            })?;
        }
        Ok(())
    }
}

fn path_matches(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual == expected)
}

struct RejectExcessElement;

impl<'de> DeserializeSeed<'de> for RejectExcessElement {
    type Value = ();

    fn deserialize<D>(self, _deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Err(serde::de::Error::custom("JSON sequence limit exceeded"))
    }
}
