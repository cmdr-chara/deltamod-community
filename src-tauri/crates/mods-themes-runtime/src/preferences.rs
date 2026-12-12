use super::*;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PreferenceData {
    #[serde(default)]
    pub unique_flags: BTreeMap<String, bool>,
}
#[derive(Clone)]
pub struct PreferenceService {
    pub(crate) runtime: Runtime,
}
impl PreferenceService {
    fn path(&self) -> PathBuf {
        self.runtime.inner.config.data_root.join("preferences.json")
    }
    pub fn get(&self, name: &str) -> Result<bool> {
        validate_flag(name)?;
        Ok(read_optional::<PreferenceData>(&self.path())?
            .unique_flags
            .get(name)
            .copied()
            .unwrap_or(false))
    }
    pub fn set(&self, name: &str, value: bool) -> Result<bool> {
        validate_flag(name)?;
        self.runtime.transaction(|rt| {
            let mut p = read_optional::<PreferenceData>(&rt.preferences().path())?;
            p.unique_flags.insert(name.to_string(), value);
            atomic_json(&rt.preferences().path(), &p)?;
            rt.emit(EventIntent::PreferencesChanged);
            Ok(value)
        })
    }
}
fn validate_flag(s: &str) -> Result<()> {
    if (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && s.as_bytes()[0].is_ascii_uppercase()
    {
        Ok(())
    } else {
        Err(RuntimeError::Invalid("invalid preference flag".into()))
    }
}
fn read_optional<T: Default + for<'de> Deserialize<'de>>(p: &Path) -> Result<T> {
    read_json_or_default(p, T::default)
}

#[derive(Clone)]
pub struct SharedService {
    pub(crate) runtime: Runtime,
}
impl SharedService {
    pub fn get(&self) -> Result<Value> {
        let p = self.runtime.inner.config.data_root.join("shared.json");
        read_json_or_default(&p, || json!([]))
    }
    pub fn set(&self, value: Value) -> Result<()> {
        let p = self.runtime.inner.config.data_root.join("shared.json");
        self.runtime.transaction(|rt| {
            let vars: Vec<WireSharedVariable> = serde_json::from_value(value.clone())
                .map_err(|e| RuntimeError::Invalid(e.to_string()))?;
            let vars = vars
                .into_iter()
                .map(WireSharedVariable::domain)
                .collect::<Result<Vec<_>>>()?;
            domain::validate_shared_variables(&vars)?;
            atomic_json(&p, &value)?;
            rt.emit(EventIntent::SharedChanged);
            Ok(())
        })
    }
}
#[derive(Deserialize)]
struct WireSharedVariable {
    name: String,
    kind: String,
    value: String,
}
impl WireSharedVariable {
    fn domain(self) -> Result<domain::SharedVariable> {
        let kind = match self.kind.as_str() {
            "text" | "Text" => domain::VariableType::Text,
            "integer" | "Integer" => domain::VariableType::Integer,
            "boolean" | "Boolean" => domain::VariableType::Boolean,
            "color" | "Color" => domain::VariableType::Color,
            "asset" | "Asset" => domain::VariableType::Asset,
            _ => return Err(RuntimeError::Invalid("invalid shared variable type".into())),
        };
        Ok(domain::SharedVariable {
            name: self.name,
            kind,
            value: self.value,
        })
    }
}
#[derive(Clone)]
pub struct SponsorService {
    pub(crate) runtime: Runtime,
}
impl SponsorService {
    pub fn list(&self) -> Result<Value> {
        let p = self.runtime.inner.config.data_root.join("sponsors.json");
        read_json_or_default(&p, || json!([]))
    }
    pub fn set(&self, value: Value) -> Result<()> {
        let p = self.runtime.inner.config.data_root.join("sponsors.json");
        let list: Vec<WireSponsor> = serde_json::from_value(value.clone())
            .map_err(|e| RuntimeError::Invalid(e.to_string()))?;
        for s in list {
            domain::validate_sponsor_manifest(&s.domain()?)?
        }
        atomic_json(&p, &value)?;
        self.runtime.emit(EventIntent::SponsorsChanged);
        Ok(())
    }
}
#[derive(Deserialize)]
struct WireSponsor {
    id: String,
    display_name: String,
    root: Option<String>,
}
impl WireSponsor {
    fn domain(&self) -> Result<domain::SponsorManifest> {
        Ok(domain::SponsorManifest {
            id: domain::SponsorId::new(&self.id)?,
            display_name: self.display_name.clone(),
            root: self
                .root
                .as_deref()
                .map(domain::AssetRef::new)
                .transpose()?,
        })
    }
}
