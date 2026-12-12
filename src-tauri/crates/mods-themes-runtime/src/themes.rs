use super::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeJson {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub built_in: bool,
    pub icon: Option<String>,
    pub music: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub soul_color: Option<String>,
}
#[derive(Clone)]
pub struct ThemeService {
    pub(crate) runtime: Runtime,
}
impl ThemeService {
    fn active_path(&self) -> PathBuf {
        self.runtime
            .inner
            .config
            .data_root
            .join("active-theme.json")
    }
    pub fn list(&self) -> Result<Vec<ThemeJson>> {
        let root = &self.runtime.inner.config.themes_root;
        ensure_safe_dir(root)?;
        let mut out = Vec::new();
        for e in fs::read_dir(root).map_err(|e| io_at(root, e))? {
            let e = e.map_err(|e| io_at(root, e))?;
            let p = e.path();
            let m = fs::symlink_metadata(&p).map_err(|x| io_at(&p, x))?;
            if !m.is_dir() || m.file_type().is_symlink() {
                continue;
            }
            let f = p.join("theme.json");
            if f.is_file() {
                out.push(read_json(&f)?)
            }
        }
        out.sort_by(|a: &ThemeJson, b| a.id.cmp(&b.id));
        Ok(out)
    }
    pub fn get(&self, id: &str) -> Result<ThemeJson> {
        let id = domain::ThemeId::new(id)?;
        let p = safe_entry(&self.runtime.inner.config.themes_root, id.as_str())?.join("theme.json");
        read_json(&p)
    }
    pub fn set_active(&self, id: &str) -> Result<ThemeJson> {
        let id = domain::ThemeId::new(id)?;
        let theme = self.get(id.as_str())?;
        atomic_json(&self.active_path(), &json!({"id":id.as_str()}))?;
        self.runtime
            .emit(EventIntent::ActiveThemeChanged { id: id.to_string() });
        Ok(theme)
    }
    pub fn active(&self) -> Result<ThemeJson> {
        let id: Value = read_json(&self.active_path())?;
        self.get(
            id.get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RuntimeError::Invalid("active theme state".into()))?,
        )
    }
    pub fn rename(&self, id: &str, name: &str, description: &str) -> Result<ThemeJson> {
        if description.chars().count() > 500 || description.chars().any(|value| value == '\0') {
            return Err(RuntimeError::Invalid("theme description".into()));
        }
        let mut t = self.get(id)?;
        let tid = domain::ThemeId::new(id)?;
        let tr = domain::ThemeRecord {
            id: tid.clone(),
            name: t.name.clone(),
            built_in: t.built_in,
            icon: None,
            music: None,
        };
        domain::reject_builtin_mutation(&tr)?;
        let import = domain::ThemeImport {
            id: tid,
            name: name.to_string(),
            files: Vec::new(),
        };
        domain::validate_theme_import(&import)?;
        t.name = name.to_string();
        t.description = Some(description.to_string());
        let p = safe_entry(&self.runtime.inner.config.themes_root, id)?.join("theme.json");
        atomic_json(&p, &t)?;
        self.runtime.emit(EventIntent::ThemesChanged);
        Ok(t)
    }
    pub fn delete(&self, id: &str) -> Result<()> {
        let t = self.get(id)?;
        let tid = domain::ThemeId::new(id)?;
        let tr = domain::ThemeRecord {
            id: tid.clone(),
            name: t.name,
            built_in: t.built_in,
            icon: None,
            music: None,
        };
        domain::reject_builtin_mutation(&tr)?;
        let active = self.active().ok();
        let available = self
            .list()?
            .into_iter()
            .map(|x| domain::ThemeId::new(&x.id))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if active.as_ref().is_some_and(|x| x.id == id) {
            let fallback = domain::active_deletion_fallback(
                &tid,
                &tid,
                &available,
                &domain::ThemeId::new(&self.runtime.inner.config.default_theme)?,
            )?;
            self.set_active(fallback.as_str())?;
        }
        let p = safe_entry(&self.runtime.inner.config.themes_root, id)?;
        remove_owned_directory(&self.runtime.inner.config.themes_root, &p)?;
        self.runtime.emit(EventIntent::ThemesChanged);
        Ok(())
    }

    pub fn import(
        &self,
        theme: ThemeJson,
        assets: Vec<domain::AssetInput>,
        validator: &dyn ThemeAssetValidator,
    ) -> Result<()> {
        let id = domain::ThemeId::new(&theme.id)?;
        let import = domain::ThemeImport {
            id: id.clone(),
            name: theme.name.clone(),
            files: assets.clone(),
        };
        domain::validate_theme_import(&import)?;
        validator.validate_assets(&assets)?;
        self.runtime.transaction(|rt| {
            let root = &rt.inner.config.themes_root;
            let final_dir = child(root, id.as_str())?;
            if final_dir.exists() {
                return Err(RuntimeError::Invalid("theme already exists".into()));
            }
            let staging = rt
                .inner
                .config
                .data_root
                .join("staging")
                .join(format!("theme-{}", id));
            if staging.exists() {
                remove_owned_directory(&rt.inner.config.data_root, &staging)?;
            }
            fs::create_dir_all(&staging).map_err(|e| io_at(&staging, e))?;
            for asset in assets {
                let destination = child(&staging, &asset.name)?;
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|e| io_at(parent, e))?;
                }
                fs::write(&destination, asset.bytes).map_err(|e| io_at(&destination, e))?;
            }
            atomic_json(&staging.join("theme.json"), &theme)?;
            rename_theme_tree(&staging, &final_dir)?;
            rt.emit(EventIntent::ThemesChanged);
            Ok(())
        })
    }
}
