use futures_util::stream::{self, StreamExt};
use md5::Md5;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

const MANIFEST_URL: &str = "https://raw.githubusercontent.com/NISUAY/bardoapi/main/manifiesto.json";
const MOJANG_VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const FABRIC_PROFILE_URL: &str = "https://meta.fabricmc.net/v2/versions/loader";
const MICROSOFT_CLIENT_ID: &str = "00000000402b5328";
const MICROSOFT_REDIRECT_URI: &str = "https://login.live.com/oauth20_desktop.srf";
const MICROSOFT_AUTHORIZE_URL: &str = "https://login.live.com/oauth20_authorize.srf";
const MICROSOFT_TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";

static CONFIG: std::sync::OnceLock<Mutex<LauncherConfig>> = std::sync::OnceLock::new();
static GAME_RUNNING: AtomicBool = AtomicBool::new(false);
static INSTALL_RUNNING: AtomicBool = AtomicBool::new(false);
static MICROSOFT_LOGIN_RUNNING: AtomicBool = AtomicBool::new(false);

struct OperationFlag(&'static AtomicBool);

impl OperationFlag {
    fn acquire(flag: &'static AtomicBool) -> Result<Self, String> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "Ya hay una instalación o un juego en curso.".to_string())?;
        Ok(Self(flag))
    }
}

impl Drop for OperationFlag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct LauncherConfig {
    nick: Option<String>,
    tipo_cuenta: Option<String>,
    uuid: Option<String>,
    microsoft_session: Option<Value>,
    ram: f64,
    fullscreen: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            nick: None,
            tipo_cuenta: None,
            uuid: None,
            microsoft_session: None,
            ram: 4.0,
            fullscreen: false,
        }
    }
}

fn config() -> std::sync::MutexGuard<'static, LauncherConfig> {
    CONFIG
        .get_or_init(|| Mutex::new(LauncherConfig::default()))
        .lock()
        .expect("launcher config lock")
}

fn config_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(base_data_dir(app)?.join("config.json"))
}

fn load_config(app: &tauri::AppHandle) {
    let path = match config_path(app) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("[Bardo] No se pudo leer la configuración guardada; se usarán valores predeterminados: {error}");
            *config() = LauncherConfig::default();
            return;
        }
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            *config() = LauncherConfig::default();
            return;
        }
        Err(error) => {
            eprintln!("[Bardo] No se pudo leer la configuración guardada; se iniciará sin sesión: {error}");
            *config() = LauncherConfig::default();
            return;
        }
    };
    let value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            eprintln!("[Bardo] La configuración guardada no tiene un formato válido; se iniciará sin sesión.");
            *config() = LauncherConfig::default();
            return;
        }
        Err(error) => {
            eprintln!(
                "[Bardo] La configuración guardada está dañada; se iniciará sin sesión: {error}"
            );
            *config() = LauncherConfig::default();
            return;
        }
    };
    let saved_account_type = value
        .get("tipoCuenta")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let saved_token = value
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty());
    let mut invalid_session = false;
    let microsoft_session = match saved_token {
        Some(token) => match decrypt_session(token).and_then(validate_microsoft_session) {
            Ok(session) => Some(session),
            Err(error) => {
                eprintln!("[Bardo] Se descartó la sesión Microsoft guardada; inicia sesión nuevamente: {error}");
                invalid_session = true;
                None
            }
        },
        None => None,
    };
    if saved_account_type.as_deref() == Some("microsoft") && microsoft_session.is_none() {
        if !invalid_session {
            eprintln!("[Bardo] No se encontró una sesión Microsoft válida; se abrirá el inicio de sesión.");
        }
        invalid_session = true;
    }

    let mut config = config();
    config.nick = (!invalid_session)
        .then(|| value.get("nick").and_then(Value::as_str).map(str::to_owned))
        .flatten();
    config.tipo_cuenta = (!invalid_session).then_some(saved_account_type).flatten();
    config.uuid = (!invalid_session)
        .then(|| value.get("uuid").and_then(Value::as_str).map(str::to_owned))
        .flatten();
    config.microsoft_session = microsoft_session;
    config.ram = value
        .get("ram")
        .and_then(Value::as_f64)
        .unwrap_or(4.0)
        .clamp(0.5, 16.0);
    config.fullscreen = value
        .get("fullscreen")
        .and_then(Value::as_bool)
        .unwrap_or(false);
}

fn save_config(app: &tauri::AppHandle) -> Result<(), String> {
    let path = config_path(app)?;
    let config = config();
    let encrypted_session = config
        .microsoft_session
        .as_ref()
        .map(encrypt_session)
        .transpose()?;
    let value = json!({
        "nick": config.nick,
        "tipoCuenta": config.tipo_cuenta,
        "uuid": config.uuid,
        "token": encrypted_session,
        "ram": config.ram,
        "fullscreen": config.fullscreen
    });
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)
            .map_err(|error| format!("No se pudo crear la carpeta de configuración: {error}"))?;
    }
    let bytes = serde_json::to_vec_pretty(&value)
        .map_err(|error| format!("No se pudo serializar la configuración: {error}"))?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, bytes)
        .map_err(|error| format!("No se pudo guardar la configuración: {error}"))?;
    replace_file(&temporary, &path)
        .map_err(|error| format!("No se pudo finalizar la configuración: {error}"))?;
    Ok(())
}

fn replace_file(temporary: &Path, destination: &Path) -> std::io::Result<()> {
    if !destination.exists() {
        return fs::rename(temporary, destination);
    }
    let backup = destination.with_extension(format!("{}.bak", std::process::id()));
    if backup.exists() {
        fs::remove_file(&backup)?;
    }
    fs::rename(destination, &backup)?;
    if let Err(error) = fs::rename(temporary, destination) {
        let _ = fs::rename(&backup, destination);
        return Err(error);
    }
    fs::remove_file(backup)
}

fn encrypt_session(session: &Value) -> Result<String, String> {
    let plaintext = serde_json::to_vec(session)
        .map_err(|error| format!("No se pudo serializar la sesión: {error}"))?;
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Security::Cryptography::{
            CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };
        let input = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
            .map_err(|error| format!("No se pudo proteger la sesión Microsoft: {error}"))?;
            let encrypted =
                std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                output.pbData.cast(),
            )));
            Ok(format!(
                "dpapi:{}",
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, encrypted)
            ))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = plaintext;
        Err("La sesión Microsoft solo puede guardarse con protección DPAPI en Windows.".to_string())
    }
}

fn decrypt_session(encrypted: &str) -> Result<Value, String> {
    let Some(encoded) = encrypted.strip_prefix("dpapi:") else {
        return Err(
            "La sesión Microsoft guardada no es válida. Inicia sesión nuevamente.".to_string(),
        );
    };
    let encrypted = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded)
        .map_err(|_| {
            "La sesión Microsoft guardada no es válida. Inicia sesión nuevamente.".to_string()
        })?;
    #[cfg(windows)]
    {
        use windows::Win32::Security::Cryptography::{
            CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };
        let input = CRYPT_INTEGER_BLOB {
            cbData: encrypted.len() as u32,
            pbData: encrypted.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
            .map_err(|_| {
                "No se pudo leer la sesión Microsoft. Inicia sesión nuevamente.".to_string()
            })?;
            let plaintext =
                std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                output.pbData.cast(),
            )));
            serde_json::from_slice(&plaintext).map_err(|_| {
                "No se pudo leer la sesión Microsoft. Inicia sesión nuevamente.".to_string()
            })
        }
    }
    #[cfg(not(windows))]
    {
        let _ = encrypted;
        Err("La sesión Microsoft solo puede leerse con protección DPAPI en Windows.".to_string())
    }
}

fn validate_microsoft_session(session: Value) -> Result<Value, String> {
    if session
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.trim().is_empty())
    {
        Ok(session)
    } else {
        Err("La sesión guardada no contiene un token de renovación válido.".to_string())
    }
}

fn normalize_loader(value: Option<&str>) -> String {
    match value.unwrap_or("vanilla").trim().to_lowercase().as_str() {
        "fabric-loader" | "fabric" => "fabric".to_string(),
        "quilt-loader" | "quilt" => "quilt".to_string(),
        "forge" => "forge".to_string(),
        "neoforge" => "neoforge".to_string(),
        "vanilla" | "" => "vanilla".to_string(),
        other => other.to_string(),
    }
}

fn normalize_catalog(manifest: &Value) -> Result<Vec<Value>, String> {
    let source = manifest
        .get("instancias")
        .and_then(Value::as_array)
        .or_else(|| manifest.get("servidores").and_then(Value::as_array))
        .ok_or_else(|| "El manifiesto remoto no contiene una lista válida.".to_string())?;

    let mut servers = Vec::new();
    for item in source {
        let Some(object) = item.as_object() else {
            continue;
        };

        let id = object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let name = object
            .get("nombre")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        let published_version = object
            .get("mcVersion")
            .or_else(|| object.get("minecraftVersion"))
            .or_else(|| object.get("versionMinecraft"))
            .or_else(|| object.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        let loader_published = object
            .get("loader")
            .or_else(|| object.get("modLoader"))
            .or_else(|| object.get("cargadorMods"))
            .and_then(Value::as_str);
        let loader = normalize_loader(loader_published);

        let active = object
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            && object
                .get("activo")
                .and_then(Value::as_bool)
                .unwrap_or(true);

        let mut files = Vec::new();
        if let Some(source_files) = object.get("files").and_then(Value::as_array) {
            for file in source_files {
                let Some(file_object) = file.as_object() else {
                    continue;
                };
                let path = file_object
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace('\\', "/")
                    .trim_start_matches('/')
                    .to_string();
                let download = file_object
                    .get("download")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        file_object
                            .get("downloads")
                            .and_then(Value::as_array)
                            .and_then(|downloads| downloads.first())
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let sha1 = file_object
                    .get("sha1")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        file_object
                            .get("hashes")
                            .and_then(|hashes| hashes.get("sha1"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("")
                    .to_lowercase();
                let sha512 = file_object
                    .get("sha512")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        file_object
                            .get("hashes")
                            .and_then(|hashes| hashes.get("sha512"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("")
                    .to_lowercase();

                if path.to_lowercase().starts_with("mods/")
                    && path.to_lowercase().ends_with(".jar")
                    && download.to_lowercase().starts_with("https://")
                    && !path.contains("..")
                {
                    files.push(json!({
                        "path": path,
                        "download": download,
                        "sha1": sha1,
                        "sha512": sha512
                    }));
                }
            }
        }

        if !id.is_empty() && !name.is_empty() && !published_version.is_empty() {
            let loader_label = loader_published
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(loader.as_str())
                .to_string();
            servers.push(json!({
                "id": id,
                "nombre": name,
                "activo": active,
                "versionMinecraft": published_version,
                "requiereMods": loader != "vanilla",
                "cargadorMods": loader,
                "loaderEtiqueta": loader_label,
                "versionLoader": object.get("loaderVersion").and_then(Value::as_str).unwrap_or("").trim(),
                "iconUrl": object.get("iconUrl").and_then(Value::as_str).unwrap_or("").trim(),
                "overridesUrl": object.get("overridesUrl").and_then(Value::as_str).unwrap_or("").trim(),
                "overridesHash": object.get("overridesHash").and_then(Value::as_str).unwrap_or("").trim().to_lowercase(),
                "tieneListaMods": object.get("files").and_then(Value::as_array).is_some(),
                "files": files
            }));
        }
    }

    if servers.is_empty() {
        return Err("El manifiesto remoto no contiene instancias utilizables.".to_string());
    }
    Ok(servers)
}

fn base_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return Ok(PathBuf::from(appdata).join("bardoclient"));
        }
    }
    app.path()
        .app_config_dir()
        .map_err(|error| format!("No se pudo resolver la carpeta de datos: {error}"))
}

fn instance_dir(app: &tauri::AppHandle, instance_id: &str) -> Result<PathBuf, String> {
    if instance_id.is_empty()
        || instance_id.contains(['/', '\\'])
        || instance_id == "."
        || instance_id == ".."
    {
        return Err("El identificador de instancia no es válido.".to_string());
    }
    Ok(base_data_dir(app)?.join("instances").join(instance_id))
}

fn state_path(app: &tauri::AppHandle, instance_id: &str) -> Result<PathBuf, String> {
    Ok(instance_dir(app, instance_id)?.join("estado-instalacion.json"))
}

fn safe_relative_path(relative: &str) -> Option<String> {
    let relative = relative
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string();
    if relative.is_empty() || relative.contains("..") {
        return None;
    }
    let path = Path::new(&relative);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    Some(relative)
}

fn path_in_root(root: &Path, relative: &str) -> Option<PathBuf> {
    let safe = safe_relative_path(relative)?;
    Some(root.join(safe.replace('/', &std::path::MAIN_SEPARATOR.to_string())))
}

fn fingerprint_instance(instance: &Value) -> Value {
    let files = instance
        .get("files")
        .and_then(Value::as_array)
        .map(|source| {
            source
                .iter()
                .filter_map(|file| file.as_object())
                .map(|file| {
                    json!({
                        "path": file.get("path").and_then(Value::as_str).unwrap_or("").trim(),
                        "sha1": file.get("sha1").and_then(Value::as_str).unwrap_or("").trim().to_lowercase(),
                        "sha512": file.get("sha512").and_then(Value::as_str).unwrap_or("").trim().to_lowercase()
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    json!({
        "id": instance.get("id").and_then(Value::as_str).unwrap_or("").trim(),
        "versionMinecraft": instance.get("versionMinecraft").and_then(Value::as_str).unwrap_or("").trim(),
        "cargadorMods": instance.get("cargadorMods").and_then(Value::as_str).unwrap_or("vanilla").trim(),
        "requiereMods": instance.get("requiereMods").and_then(Value::as_bool).unwrap_or(false),
        "versionLoader": instance.get("versionLoader").and_then(Value::as_str).unwrap_or("").trim(),
        "overridesUrl": instance.get("overridesUrl").and_then(Value::as_str).unwrap_or("").trim(),
        "overridesHash": instance.get("overridesHash").and_then(Value::as_str).unwrap_or("").trim().to_lowercase(),
        "tieneListaMods": instance.get("tieneListaMods").and_then(Value::as_bool).unwrap_or(false),
        "files": files
    })
}

fn sha1_hex(bytes: &[u8]) -> String {
    hex::encode(Sha1::digest(bytes))
}

fn sha512_hex(bytes: &[u8]) -> String {
    hex::encode(Sha512::digest(bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn offline_uuid(username: &str) -> String {
    let mut digest = Md5::digest(format!("OfflinePlayer:{username}").as_bytes());
    digest[6] = (digest[6] & 0x0f) | 0x30;
    digest[8] = (digest[8] & 0x3f) | 0x80;
    let value = hex::encode(digest);
    format!(
        "{}-{}-{}-{}-{}",
        &value[0..8],
        &value[8..12],
        &value[12..16],
        &value[16..20],
        &value[20..32]
    )
}

fn mod_file_is_valid(path: &Path, file: &Value) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    if bytes.is_empty() {
        return false;
    }
    if let Some(expected) = file
        .get("sha512")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        return sha512_hex(&bytes).eq_ignore_ascii_case(expected.trim());
    }
    if let Some(expected) = file
        .get("sha1")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        return sha1_hex(&bytes).eq_ignore_ascii_case(expected.trim());
    }
    true
}

fn emit_progress(app: &tauri::AppHandle, estado: &str, mensaje: &str, porcentaje: Option<u32>) {
    let mut payload = json!({
        "estado": estado,
        "mensaje": mensaje
    });
    if let Some(porcentaje) = porcentaje {
        payload["porcentaje"] = json!(porcentaje);
    }
    let _ = app.emit("juego:progreso", payload);
}

fn normalized_instance_from_payload(datos: Option<Value>) -> Result<Value, String> {
    let instance = datos
        .as_ref()
        .and_then(|payload| payload.get("instancia"))
        .or_else(|| datos.as_ref())
        .cloned()
        .unwrap_or(Value::Null);
    let id = instance
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let name = instance
        .get("nombre")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mc_version = instance
        .get("versionMinecraft")
        .or_else(|| instance.get("mcVersion"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !regex::Regex::new(r"^[A-Za-z0-9_-]{1,64}$")
        .map(|pattern| pattern.is_match(&id))
        .unwrap_or(false)
        || !regex::Regex::new(r"^\d+\.\d+(?:\.\d+)?(?:-[A-Za-z0-9._-]+)?$")
            .map(|pattern| pattern.is_match(&mc_version))
            .unwrap_or(false)
    {
        return Err("Instancia inválida.".to_string());
    }
    let loader = normalize_loader(
        instance
            .get("cargadorMods")
            .or_else(|| instance.get("loader"))
            .and_then(Value::as_str),
    );
    if !matches!(
        loader.as_str(),
        "vanilla" | "fabric" | "forge" | "neoforge" | "quilt"
    ) {
        return Err("El cargador de mods no es compatible.".to_string());
    }
    let overrides_url = instance
        .get("overridesUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !overrides_url.is_empty() && !overrides_url.to_lowercase().starts_with("https://") {
        return Err("La URL de overrides debe usar HTTPS.".to_string());
    }
    let files = instance
        .get("files")
        .and_then(Value::as_array)
        .map(|source| {
            source
                .iter()
                .filter_map(|file| {
                    let path = file
                        .get("path")
                        .and_then(Value::as_str)?
                        .replace('\\', "/")
                        .trim_start_matches('/')
                        .to_string();
                    let download = file.get("download").and_then(Value::as_str)?.trim();
                    if !path.to_lowercase().starts_with("mods/")
                        || !path.to_lowercase().ends_with(".jar")
                        || path.contains("..")
                        || !download.to_lowercase().starts_with("https://")
                    {
                        return None;
                    }
                    Some(json!({
                        "path": path,
                        "download": download,
                        "sha1": file.get("sha1").and_then(Value::as_str).unwrap_or("").trim().to_lowercase(),
                        "sha512": file.get("sha512").and_then(Value::as_str).unwrap_or("").trim().to_lowercase()
                    }))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(json!({
        "id": id,
        "nombre": name,
        "activo": instance.get("activo").and_then(Value::as_bool).unwrap_or(true),
        "versionMinecraft": mc_version,
        "requiereMods": instance.get("requiereMods").and_then(Value::as_bool).unwrap_or(loader != "vanilla"),
        "cargadorMods": loader,
        "loaderEtiqueta": instance.get("loaderEtiqueta").and_then(Value::as_str).unwrap_or(loader.as_str()),
        "versionLoader": instance.get("versionLoader").and_then(Value::as_str).unwrap_or("").trim(),
        "overridesUrl": overrides_url,
        "overridesHash": instance.get("overridesHash").and_then(Value::as_str).unwrap_or("").trim().to_lowercase(),
        "tieneListaMods": instance.get("tieneListaMods").and_then(Value::as_bool).unwrap_or(!files.is_empty()),
        "files": files
    }))
}

fn chrono_like_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{seconds}")
}

fn walk_mod_jars(directory: &Path, relative: &str, jars: &mut Vec<String>) -> Result<(), String> {
    let scan = if relative.is_empty() {
        directory.to_path_buf()
    } else {
        directory.join(relative)
    };
    let entries = match fs::read_dir(&scan) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().replace('\\', "/");
        let next_relative = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        if file_type.is_dir() {
            walk_mod_jars(directory, &next_relative, jars)?;
        } else if file_type.is_file() && name.to_lowercase().ends_with(".jar") {
            jars.push(format!("mods/{next_relative}").to_lowercase());
        }
    }
    Ok(())
}

async fn sincronizar_mods(
    app: &tauri::AppHandle,
    game_directory: &Path,
    instance: &Value,
) -> Result<(), String> {
    let enabled = instance
        .get("tieneListaMods")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return Ok(());
    }
    let mods_directory = game_directory.join("mods");
    fs::create_dir_all(&mods_directory).map_err(|error| error.to_string())?;

    let files = instance
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let expected: std::collections::HashSet<String> = files
        .iter()
        .filter_map(|file| file.get("path").and_then(Value::as_str))
        .map(|path| path.trim().replace('\\', "/").to_lowercase())
        .collect();

    let mut existing = Vec::new();
    walk_mod_jars(&mods_directory, "", &mut existing)?;
    for relative in existing {
        if !expected.contains(&relative) {
            if let Some(relative_disk) = relative.strip_prefix("mods/") {
                let destination = mods_directory
                    .join(relative_disk.replace('/', &std::path::MAIN_SEPARATOR.to_string()));
                let _ = fs::remove_file(destination);
            }
        }
    }

    let total = files.len().max(1);
    for (index, file) in files.iter().enumerate() {
        let relative = file.get("path").and_then(Value::as_str).unwrap_or("");
        let download = file.get("download").and_then(Value::as_str).unwrap_or("");
        let strip_mods = relative
            .replace('\\', "/")
            .strip_prefix("mods/")
            .ok_or_else(|| "La ruta de un mod no es válida.".to_string())?
            .to_string();
        let destination = path_in_root(&mods_directory, &strip_mods)
            .ok_or_else(|| "La ruta de un mod no es segura.".to_string())?;

        if !mod_file_is_valid(&destination, file) {
            if download.is_empty() {
                return Err("El manifiesto no incluye la descarga de un mod.".to_string());
            }
            emit_progress(
                app,
                "descargando",
                "DESCARGANDO MODS...",
                Some((index as u32 * 100) / total as u32),
            );
            let response = reqwest::Client::new()
                .get(download)
                .header(reqwest::header::ACCEPT, "application/octet-stream")
                .timeout(std::time::Duration::from_secs(60))
                .send()
                .await
                .map_err(|error| format!("No se pudo descargar un mod: {error}"))?;
            if !response.status().is_success() {
                return Err(format!(
                    "No se pudo descargar un mod: HTTP {}.",
                    response.status()
                ));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|error| format!("No se pudo leer un mod: {error}"))?;
            if let Some(expected) = file
                .get("sha512")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                if !sha512_hex(&bytes).eq_ignore_ascii_case(expected.trim()) {
                    return Err(format!(
                        "El hash SHA-512 no coincide para {}.",
                        destination
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    ));
                }
            } else if let Some(expected) = file
                .get("sha1")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                if !sha1_hex(&bytes).eq_ignore_ascii_case(expected.trim()) {
                    return Err(format!(
                        "El hash SHA-1 no coincide para {}.",
                        destination
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    ));
                }
            }
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let temporary = destination.with_extension(format!(
                "{}.tmp",
                destination
                    .extension()
                    .unwrap_or_default()
                    .to_string_lossy()
            ));
            fs::write(&temporary, &bytes).map_err(|error| error.to_string())?;
            replace_file(&temporary, &destination).map_err(|error| error.to_string())?;
        }
        emit_progress(
            app,
            "descargando",
            "DESCARGANDO MODS...",
            Some(((index + 1) as u32 * 100) / total as u32),
        );
    }
    Ok(())
}

async fn aplicar_overrides(
    app: &tauri::AppHandle,
    game_directory: &Path,
    instance: &Value,
    applied_hash: &mut String,
) -> Result<(), String> {
    let url = instance
        .get("overridesUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if url.is_empty() {
        *applied_hash = String::new();
        return Ok(());
    }

    emit_progress(app, "descargando", "APLICANDO CONFIGURACIÓN...", Some(0));
    let response = reqwest::Client::new()
        .get(url)
        .header(reqwest::header::ACCEPT, "application/octet-stream")
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await
        .map_err(|error| format!("No se pudieron descargar los overrides: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "No se pudieron descargar los overrides: HTTP {}.",
            response.status()
        ));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("No se pudieron leer los overrides: {error}"))?;
    let actual_hash = sha256_hex(&bytes);
    *applied_hash = actual_hash.clone();
    if let Some(expected) = instance
        .get("overridesHash")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        if !actual_hash.eq_ignore_ascii_case(expected.trim()) {
            return Err("El hash de overrides no coincide.".to_string());
        }
    }

    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| "El paquete de overrides no es un ZIP válido.".to_string())?;
    if archive.len() > 5000 {
        return Err("El paquete de overrides contiene demasiados archivos.".to_string());
    }
    let allowed_roots = [
        "config",
        "defaultconfigs",
        "resourcepacks",
        "shaderpacks",
        "kubejs",
        "scripts",
        "datapacks",
    ];
    let mut extracted_bytes = 0usize;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("No se pudo leer los overrides: {error}"))?;
        if entry.is_dir() {
            continue;
        }
        let relative = entry
            .name()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_string();
        let lower = relative.to_lowercase();
        let root = lower.split('/').next().unwrap_or("");
        if !allowed_roots.contains(&root) {
            continue;
        }
        if lower.ends_with("/options.txt")
            || lower == "options.txt"
            || lower.contains("/saves/")
            || lower.starts_with("saves/")
            || lower.ends_with("/servers.dat")
            || lower == "servers.dat"
        {
            continue;
        }
        let Some(destination) = path_in_root(game_directory, &relative) else {
            continue;
        };
        let mut content = Vec::new();
        entry
            .read_to_end(&mut content)
            .map_err(|error| format!("No se pudo extraer un override: {error}"))?;
        extracted_bytes = extracted_bytes.saturating_add(content.len());
        if extracted_bytes > 512 * 1024 * 1024 {
            return Err("El paquete de overrides supera el límite de seguridad.".to_string());
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(destination, content).map_err(|error| error.to_string())?;
    }
    emit_progress(app, "descargando", "APLICANDO CONFIGURACIÓN...", Some(100));
    Ok(())
}

fn required_java_for_minecraft(mc_version: &str) -> u32 {
    let parts: Vec<&str> = mc_version.split('.').collect();
    let major = parts
        .first()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1);
    let minor = parts
        .get(1)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let patch = parts
        .get(2)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    if major >= 26 {
        25
    } else if major == 1 && (minor > 20 || (minor == 20 && patch >= 5)) {
        21
    } else if major == 1 && minor >= 18 {
        17
    } else if major == 1 && minor == 17 {
        16
    } else {
        8
    }
}

fn java_version(executable: &Path) -> Option<u32> {
    let output = std::process::Command::new(executable)
        .arg("-version")
        .output()
        .ok()?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let marker = text.find("version \"")?;
    let remainder = &text[marker + "version \"".len()..];
    let version_text = remainder.split('"').next().unwrap_or("");
    let major_text = if version_text.starts_with("1.") {
        version_text.split('.').nth(1).unwrap_or("")
    } else {
        version_text.split('.').next().unwrap_or("")
    };
    major_text.parse::<u32>().ok()
}

fn find_installed_java(required: u32, base: &Path) -> Option<PathBuf> {
    let portable = base
        .join("runtime")
        .join("java")
        .join(format!("temurin-{required}"));
    let mut candidates = vec![
        portable.join("bin").join("javaw.exe"),
        portable.join("bin").join("java.exe"),
    ];
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        let java_home = PathBuf::from(java_home);
        candidates.push(java_home.join("bin").join("javaw.exe"));
        candidates.push(java_home.join("bin").join("java.exe"));
    }
    if let Ok(program_files) = std::env::var("ProgramFiles") {
        for provider in ["Eclipse Adoptium", "Java"] {
            let root = PathBuf::from(&program_files).join(provider);
            if let Ok(entries) = fs::read_dir(root) {
                for entry in entries.flatten() {
                    if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                        let bin = entry.path().join("bin");
                        candidates.push(bin.join("javaw.exe"));
                        candidates.push(bin.join("java.exe"));
                    }
                }
            }
        }
    }
    candidates
        .into_iter()
        .find(|candidate| java_version(candidate).is_some_and(|major| major >= required))
}

async fn resolver_java_para_minecraft(
    app: &tauri::AppHandle,
    mc_version: &str,
) -> Result<PathBuf, String> {
    let required = required_java_for_minecraft(mc_version);
    let base = base_data_dir(app)?;
    if let Some(existing) = find_installed_java(required, &base) {
        return Ok(existing);
    }

    let directory = base.join("runtime").join("java");
    let destination = directory.join(format!("temurin-{required}"));
    let portable_javaw = destination.join("bin").join("javaw.exe");
    if java_version(&portable_javaw).is_some_and(|major| major >= required) {
        return Ok(portable_javaw);
    }

    let architecture = if std::env::consts::ARCH == "aarch64" {
        "aarch64"
    } else {
        "x64"
    };
    let build_url = |runtime_type: &str| {
        format!(
            "https://api.adoptium.net/v3/binary/latest/{required}/ga/windows/{architecture}/{runtime_type}/hotspot/normal/eclipse"
        )
    };

    emit_progress(
        app,
        "descargando",
        &format!("DESCARGANDO JAVA {required}..."),
        Some(0),
    );
    let client = reqwest::Client::new();
    let mut response = client
        .get(build_url("jre"))
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .map_err(|error| format!("No se pudo preparar Java {required}: {error}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        response = client
            .get(build_url("jdk"))
            .timeout(std::time::Duration::from_secs(600))
            .send()
            .await
            .map_err(|error| format!("No se pudo preparar Java {required}: {error}"))?;
    }
    if !response.status().is_success() {
        return Err(format!(
            "No se pudo preparar Java {required}: Temurin respondió HTTP {}.",
            response.status()
        ));
    }
    if let Some(length) = response.content_length() {
        if length > 400 * 1024 * 1024 {
            return Err("El runtime de Java excede el tamaño seguro.".to_string());
        }
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("No se pudo descargar Java {required}: {error}"))?;
    if bytes.is_empty() || bytes.len() > 400 * 1024 * 1024 {
        return Err("La descarga del runtime de Java es inválida.".to_string());
    }

    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| "El paquete de Temurin no es un ZIP válido.".to_string())?;
    let mut prefix = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("No se pudo leer Temurin: {error}"))?;
        let name = entry.name().replace('\\', "/");
        if name.to_lowercase().ends_with("/bin/javaw.exe")
            || name.to_lowercase().starts_with("bin/javaw.exe")
        {
            let lower = name.to_lowercase();
            if let Some(index_bin) = lower.rfind("bin/javaw.exe") {
                prefix = Some(name[..index_bin].to_string());
            }
            break;
        }
    }
    let prefix =
        prefix.ok_or_else(|| "El paquete de Temurin no contiene javaw.exe.".to_string())?;
    let temporary = directory.join(format!(".temurin-{required}-{}", std::process::id()));
    fs::remove_dir_all(&temporary).ok();
    fs::create_dir_all(&temporary).map_err(|error| error.to_string())?;

    let processed_total = archive.len();
    let mut processed = 0usize;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("No se pudo leer Temurin: {error}"))?;
        let name = entry.name().replace('\\', "/");
        if !name.starts_with(&prefix) {
            continue;
        }
        let relative = name[prefix.len()..].trim_start_matches('/');
        if relative.is_empty() || entry.is_dir() {
            continue;
        }
        let Some(destination) = path_in_root(&temporary, relative) else {
            continue;
        };
        let mut content = Vec::new();
        entry
            .read_to_end(&mut content)
            .map_err(|error| format!("No se pudo extraer Temurin: {error}"))?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(destination, content).map_err(|error| error.to_string())?;
        processed += 1;
        if processed % 50 == 0 {
            emit_progress(
                app,
                "descargando",
                &format!("PREPARANDO JAVA {required}..."),
                Some(((processed as u32 * 99) / processed_total as u32).min(99)),
            );
        }
    }

    let temporary_javaw = temporary.join("bin").join("javaw.exe");
    if java_version(&temporary_javaw).is_none_or(|major| major < required) {
        let _ = fs::remove_dir_all(&temporary);
        return Err(format!(
            "Temurin no instaló una versión compatible de Java {required}."
        ));
    }
    fs::remove_dir_all(&destination).ok();
    fs::rename(&temporary, &destination).map_err(|error| error.to_string())?;
    emit_progress(
        app,
        "descargando",
        &format!("JAVA {required} LISTO"),
        Some(100),
    );
    Ok(destination.join("bin").join("javaw.exe"))
}

fn safe_url(value: &str) -> Result<reqwest::Url, String> {
    let url =
        reqwest::Url::parse(value).map_err(|error| format!("URL de descarga inválida: {error}"))?;
    if url.scheme() != "https" {
        return Err("Las descargas del juego deben usar HTTPS.".to_string());
    }
    Ok(url)
}

async fn download_bytes(url: &str, label: &str) -> Result<Vec<u8>, String> {
    let url = safe_url(url)?;
    let response = reqwest::Client::new()
        .get(url)
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .map_err(|error| format!("{label}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("{label}: HTTP {}.", response.status()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("{label}: {error}"))?;
    Ok(bytes.to_vec())
}

async fn download_json(url: &str, label: &str) -> Result<Value, String> {
    let bytes = download_bytes(url, label).await?;
    serde_json::from_slice(&bytes).map_err(|error| format!("{label}: JSON inválido: {error}"))
}

async fn download_cached(
    url: &str,
    destination: &Path,
    expected_sha1: Option<&str>,
    label: &str,
) -> Result<(), String> {
    if let Ok(existing) = fs::read(destination) {
        if !existing.is_empty()
            && expected_sha1
                .map(|expected| sha1_hex(&existing).eq_ignore_ascii_case(expected))
                .unwrap_or(true)
        {
            return Ok(());
        }
    }
    let bytes = download_bytes(url, label).await?;
    if bytes.is_empty() {
        return Err(format!("{label}: el archivo descargado está vacío."));
    }
    if let Some(expected) = expected_sha1.filter(|value| !value.is_empty()) {
        if !sha1_hex(&bytes).eq_ignore_ascii_case(expected) {
            return Err(format!("{label}: el hash SHA-1 no coincide."));
        }
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = destination.with_extension(format!("{}.download", std::process::id()));
    fs::write(&temporary, bytes).map_err(|error| format!("{label}: {error}"))?;
    if let Err(error) = replace_file(&temporary, destination) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("{label}: no se pudo guardar: {error}"));
    }
    Ok(())
}

fn rules_allow(value: &Value) -> bool {
    let Some(rules) = value.get("rules").and_then(Value::as_array) else {
        return true;
    };
    let mut allowed = false;
    for rule in rules {
        let Some(action) = rule.get("action").and_then(Value::as_str) else {
            continue;
        };
        let mut matches = true;
        if let Some(os) = rule.get("os").and_then(Value::as_object) {
            if let Some(name) = os.get("name").and_then(Value::as_str) {
                matches &= name == "windows";
            }
            if let Some(arch) = os.get("arch").and_then(Value::as_str) {
                let host = if cfg!(target_arch = "x86_64") {
                    "x86_64"
                } else if cfg!(target_arch = "aarch64") {
                    "aarch64"
                } else {
                    "x86"
                };
                matches &= arch == host || (arch == "x86" && host == "x86_64");
            }
            if let Some(version) = os.get("version").and_then(Value::as_str) {
                matches &= regex::Regex::new(version)
                    .map(|pattern| pattern.is_match("10.0"))
                    .unwrap_or(false);
            }
        }
        if let Some(features) = rule.get("features").and_then(Value::as_object) {
            for (feature, expected) in features {
                let current = match feature.as_str() {
                    "is_demo_user"
                    | "has_custom_resolution"
                    | "has_quick_plays_support"
                    | "is_quick_play_singleplayer"
                    | "is_quick_play_multiplayer"
                    | "is_quick_play_realms" => false,
                    _ => false,
                };
                matches &= expected.as_bool().unwrap_or(false) == current;
            }
        }
        if matches {
            allowed = action == "allow";
        }
    }
    allowed
}

fn maven_relative_path(coordinate: &str) -> Result<String, String> {
    let (coordinate, extension) = coordinate
        .split_once('@')
        .map(|(coordinate, extension)| (coordinate, extension))
        .unwrap_or((coordinate, "jar"));
    let parts: Vec<&str> = coordinate.split(':').collect();
    if parts.len() < 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(format!("Coordenada Maven inválida: {coordinate}"));
    }
    let group_path = parts[0].replace('.', "/");
    let artifact = parts[1];
    let version = parts[2];
    let classifier = parts
        .get(3)
        .map(|value| format!("-{value}"))
        .unwrap_or_default();
    Ok(format!(
        "{group_path}/{artifact}/{version}/{artifact}-{version}{classifier}.{extension}"
    ))
}

fn library_url_and_path(library: &Value) -> Result<(String, String, Option<String>), String> {
    let artifact = library
        .get("downloads")
        .and_then(|value| value.get("artifact"));
    if let Some(artifact) = artifact {
        let url = artifact
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "Una librería no incluye URL de descarga.".to_string())?
            .to_string();
        let path = artifact
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "Una librería no incluye ruta Maven.".to_string())?
            .to_string();
        let sha1 = artifact
            .get("sha1")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Ok((url, path, sha1));
    }
    let coordinate = library
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Una librería no incluye coordenada Maven.".to_string())?;
    let path = maven_relative_path(coordinate)?;
    let repository = library
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("https://libraries.minecraft.net/");
    Ok((
        format!("{}{}", repository.trim_end_matches('/'), format!("/{path}")),
        path,
        None,
    ))
}

fn merge_argument_lists(base: &Value, loader: &Value, key: &str) -> Vec<Value> {
    let mut values = base
        .pointer(&format!("/arguments/{key}"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    values.extend(
        loader
            .pointer(&format!("/arguments/{key}"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    values
}

fn maven_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    path_in_root(root, relative).ok_or_else(|| "La ruta de una librería no es segura.".to_string())
}

async fn resolve_version_json(runtime: &Path, minecraft_version: &str) -> Result<Value, String> {
    let version_file = runtime
        .join("versions")
        .join(minecraft_version)
        .join(format!("{minecraft_version}.json"));
    if let Ok(bytes) = fs::read(&version_file) {
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            if value.get("id").and_then(Value::as_str) == Some(minecraft_version) {
                return Ok(value);
            }
        }
    }

    let manifest_file = runtime.join("version_manifest_v2.json");
    let cached_manifest = fs::read(&manifest_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let manifest = if let Some(manifest) = cached_manifest {
        manifest
    } else {
        let bytes = download_bytes(
            MOJANG_VERSION_MANIFEST_URL,
            "No se pudo descargar el manifiesto de Mojang",
        )
        .await?;
        let manifest = serde_json::from_slice::<Value>(&bytes)
            .map_err(|error| format!("El manifiesto de Mojang no es válido: {error}"))?;
        if let Some(parent) = manifest_file.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(&manifest_file, bytes)
            .map_err(|error| format!("No se pudo guardar el manifiesto de Mojang: {error}"))?;
        manifest
    };
    let entry = manifest
        .get("versions")
        .and_then(Value::as_array)
        .and_then(|versions| {
            versions.iter().find(|version| {
                version.get("id").and_then(Value::as_str) == Some(minecraft_version)
            })
        })
        .ok_or_else(|| {
            format!("Minecraft {minecraft_version} no aparece en el manifiesto oficial de Mojang.")
        })?;
    let metadata_url = entry
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "Mojang no publicó la URL del perfil de versión.".to_string())?;
    let metadata_bytes =
        download_bytes(metadata_url, "No se pudo descargar el perfil de Mojang").await?;
    if let Some(expected) = entry.get("sha1").and_then(Value::as_str) {
        if !sha1_hex(&metadata_bytes).eq_ignore_ascii_case(expected) {
            return Err("El hash SHA-1 del perfil de Minecraft no coincide.".to_string());
        }
    }
    let metadata = serde_json::from_slice::<Value>(&metadata_bytes)
        .map_err(|error| format!("El perfil de Minecraft no es JSON válido: {error}"))?;
    if metadata.get("id").and_then(Value::as_str) != Some(minecraft_version) {
        return Err(
            "El perfil descargado de Mojang no corresponde a la versión solicitada.".to_string(),
        );
    }
    if let Some(parent) = version_file.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(
        &version_file,
        serde_json::to_vec_pretty(&metadata).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("No se pudo guardar el perfil de Minecraft: {error}"))?;
    Ok(metadata)
}

async fn resolve_fabric_profile(
    runtime: &Path,
    minecraft_version: &str,
    requested_loader: &str,
) -> Result<Value, String> {
    let loader_version = if requested_loader.is_empty() {
        let versions = download_json(
            &format!("{FABRIC_PROFILE_URL}/{minecraft_version}"),
            "No se pudo consultar Fabric",
        )
        .await?;
        versions
            .as_array()
            .and_then(|items| {
                items.iter().find(|item| {
                    item.pointer("/loader/stable").and_then(Value::as_bool) == Some(true)
                })
            })
            .and_then(|item| item.pointer("/loader/version"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!("Fabric no ofrece una versión estable para Minecraft {minecraft_version}.")
            })?
            .to_string()
    } else {
        requested_loader.to_string()
    };
    if !loader_version
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
    {
        return Err("La versión solicitada de Fabric no es válida.".to_string());
    }
    let cache_file = runtime
        .join("profiles")
        .join("fabric")
        .join(format!("{minecraft_version}-{loader_version}.json"));
    if let Ok(bytes) = fs::read(&cache_file) {
        if let Ok(profile) = serde_json::from_slice::<Value>(&bytes) {
            if profile.get("inheritsFrom").and_then(Value::as_str) == Some(minecraft_version) {
                return Ok(profile);
            }
        }
    }
    let profile = download_json(
        &format!("{FABRIC_PROFILE_URL}/{minecraft_version}/{loader_version}/profile/json"),
        "No se pudo descargar el perfil de Fabric",
    )
    .await?;
    if profile.get("inheritsFrom").and_then(Value::as_str) != Some(minecraft_version) {
        return Err(
            "El perfil de Fabric no hereda de la versión de Minecraft esperada.".to_string(),
        );
    }
    let profile_id = profile
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| {
            id.chars()
                .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
        })
        .ok_or_else(|| "Fabric devolvió un identificador de perfil inválido.".to_string())?;
    let profile_file = runtime
        .join("versions")
        .join(profile_id)
        .join(format!("{profile_id}.json"));
    if let Some(parent) = profile_file.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(
        profile_file,
        serde_json::to_vec_pretty(&profile).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("No se pudo guardar el perfil de Fabric: {error}"))?;
    if let Some(parent) = cache_file.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(
        cache_file,
        serde_json::to_vec_pretty(&profile).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("No se pudo guardar la caché del perfil Fabric: {error}"))?;
    Ok(profile)
}

fn extract_natives(archive_bytes: &[u8], destination: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(archive_bytes))
        .map_err(|error| format!("El paquete de librerías nativas no es válido: {error}"))?;
    if archive.len() > 10000 {
        return Err("El paquete de librerías nativas contiene demasiados archivos.".to_string());
    }
    let mut total = 0usize;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("No se pudo leer una librería nativa: {error}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        if name.starts_with("META-INF/") || name.to_lowercase().starts_with("meta-inf/") {
            continue;
        }
        let Some(path) = path_in_root(destination, &name) else {
            continue;
        };
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("No se pudo extraer una librería nativa: {error}"))?;
        total = total.saturating_add(bytes.len());
        if total > 512 * 1024 * 1024 {
            return Err("Las librerías nativas exceden el límite seguro.".to_string());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(path, bytes).map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn ensure_minecraft_files(
    app: &tauri::AppHandle,
    runtime: &Path,
    minecraft_version: &str,
    loader: &str,
    requested_loader: &str,
) -> Result<(Value, Value, PathBuf, PathBuf, Vec<PathBuf>, String), String> {
    emit_progress(
        app,
        "preparando",
        "PREPARANDO ARCHIVOS DE MINECRAFT...",
        None,
    );
    let base_profile = resolve_version_json(runtime, minecraft_version).await?;
    let loader_profile = if loader == "fabric" {
        Some(resolve_fabric_profile(runtime, minecraft_version, requested_loader).await?)
    } else {
        None
    };
    let mut effective_profile = base_profile.clone();
    let mut libraries = base_profile
        .get("libraries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(loader_profile) = &loader_profile {
        libraries.extend(
            loader_profile
                .get("libraries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        if let Some(object) = effective_profile.as_object_mut() {
            if let Some(main_class) = loader_profile.get("mainClass") {
                object.insert("mainClass".to_string(), main_class.clone());
            }
            object.insert("libraries".to_string(), Value::Array(libraries.clone()));
            let game_args = merge_argument_lists(&base_profile, loader_profile, "game");
            let jvm_args = merge_argument_lists(&base_profile, loader_profile, "jvm");
            object.insert(
                "arguments".to_string(),
                json!({ "game": game_args, "jvm": jvm_args }),
            );
        }
    }

    let version_directory = runtime.join("versions").join(minecraft_version);
    let client_jar = version_directory.join(format!("{minecraft_version}.jar"));
    let client_download = base_profile
        .pointer("/downloads/client")
        .ok_or_else(|| "Mojang no publicó el archivo client.jar.".to_string())?;
    let client_url = client_download
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "Mojang no publicó la URL del client.jar.".to_string())?;
    let client_sha1 = client_download.get("sha1").and_then(Value::as_str);
    download_cached(
        client_url,
        &client_jar,
        client_sha1,
        "No se pudo descargar Minecraft",
    )
    .await?;

    let libraries_root = runtime.join("libraries");
    let natives_directory = version_directory.join("natives");
    fs::create_dir_all(&libraries_root).map_err(|error| error.to_string())?;
    let mut classpath = vec![client_jar.clone()];
    let mut native_archives = Vec::new();
    let mut seen_libraries = HashSet::new();
    for library in &libraries {
        if !rules_allow(library) {
            continue;
        }
        if let Some((url, relative, sha1)) = library
            .get("downloads")
            .and_then(|downloads| downloads.get("artifact"))
            .map(|_| library_url_and_path(library))
            .transpose()?
        {
            if seen_libraries.insert(relative.to_lowercase()) {
                let file = maven_path(&libraries_root, &relative)?;
                download_cached(
                    &url,
                    &file,
                    sha1.as_deref(),
                    "No se pudo descargar una librería de Minecraft",
                )
                .await?;
                classpath.push(file);
            }
        } else if library.get("downloads").is_none() {
            let (url, relative, sha1) = library_url_and_path(library)?;
            if seen_libraries.insert(relative.to_lowercase()) {
                let file = maven_path(&libraries_root, &relative)?;
                download_cached(
                    &url,
                    &file,
                    sha1.as_deref(),
                    "No se pudo descargar una librería de Fabric",
                )
                .await?;
                classpath.push(file);
            }
        }

        let native_classifier = library
            .pointer("/natives/windows")
            .and_then(Value::as_str)
            .map(|classifier| {
                classifier.replace(
                    "${arch}",
                    if cfg!(target_pointer_width = "64") {
                        "64"
                    } else {
                        "32"
                    },
                )
            });
        if let Some(classifier) = native_classifier {
            let native = library.pointer(&format!("/downloads/classifiers/{classifier}"));
            if let Some(native) = native {
                let url = native
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Una librería nativa no incluye URL.".to_string())?;
                let relative = native
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Una librería nativa no incluye ruta.".to_string())?;
                let path = maven_path(&libraries_root, relative)?;
                let sha1 = native.get("sha1").and_then(Value::as_str);
                download_cached(url, &path, sha1, "No se pudo descargar una librería nativa")
                    .await?;
                native_archives.push(path);
            }
        }
    }

    let mut native_archives = native_archives;
    native_archives.sort();
    let mut native_marker = String::new();
    let mut native_archive_contents = Vec::new();
    for archive_path in native_archives {
        let bytes = fs::read(archive_path).map_err(|error| error.to_string())?;
        native_marker.push_str(&sha1_hex(&bytes));
        native_marker.push('\n');
        native_archive_contents.push(bytes);
    }
    let marker_file = natives_directory.join(".bardo-ready");
    let natives_match = fs::read_to_string(&marker_file)
        .map(|stored| stored == native_marker)
        .unwrap_or(false);
    if !natives_match {
        if natives_directory.exists() {
            fs::remove_dir_all(&natives_directory).map_err(|error| error.to_string())?;
        }
        fs::create_dir_all(&natives_directory).map_err(|error| error.to_string())?;
        for bytes in native_archive_contents {
            extract_natives(&bytes, &natives_directory)?;
        }
        fs::write(&marker_file, native_marker).map_err(|error| error.to_string())?;
    }

    let asset_index = base_profile
        .get("assetIndex")
        .ok_or_else(|| "Minecraft no publicó el índice de assets.".to_string())?;
    let asset_index_id = asset_index
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "El índice de assets no tiene identificador.".to_string())?;
    let asset_index_url = asset_index
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "El índice de assets no tiene URL.".to_string())?;
    let assets_root = runtime.join("assets");
    let asset_index_file = assets_root
        .join("indexes")
        .join(format!("{asset_index_id}.json"));
    download_cached(
        asset_index_url,
        &asset_index_file,
        asset_index.get("sha1").and_then(Value::as_str),
        "No se pudo descargar el índice de recursos",
    )
    .await?;
    let index_bytes = fs::read(&asset_index_file)
        .map_err(|error| format!("No se pudo leer el índice de assets: {error}"))?;
    let index = serde_json::from_slice::<Value>(&index_bytes)
        .map_err(|error| format!("El índice de assets no es válido: {error}"))?;
    let objects = index
        .get("objects")
        .and_then(Value::as_object)
        .ok_or_else(|| "El índice de assets no contiene objetos.".to_string())?;
    let missing: Vec<(String, PathBuf)> = objects
        .values()
        .filter_map(|object| {
            let hash = object.get("hash")?.as_str()?;
            let prefix = hash.get(..2)?;
            if hash.len() != 40 || !hash.chars().all(|character| character.is_ascii_hexdigit()) {
                return None;
            }
            let destination = assets_root.join("objects").join(prefix).join(hash);
            let valid = fs::read(&destination)
                .map(|bytes| sha1_hex(&bytes).eq_ignore_ascii_case(hash))
                .unwrap_or(false);
            (!valid).then(|| {
                (
                    format!(
                        "https://resources.download.minecraft.net/{}/{}",
                        prefix, hash
                    ),
                    destination,
                )
            })
        })
        .collect();
    let asset_total = missing.len().max(1);
    let client = reqwest::Client::new();
    let mut completed = 0usize;
    let mut pending = stream::iter(missing.into_iter().map(|(url, path)| {
        let client = client.clone();
        async move {
            let parsed = safe_url(&url)?;
            let response = client
                .get(parsed)
                .timeout(std::time::Duration::from_secs(120))
                .send()
                .await
                .map_err(|error| format!("No se pudo descargar un asset: {error}"))?;
            if !response.status().is_success() {
                return Err(format!(
                    "No se pudo descargar un asset: HTTP {}.",
                    response.status()
                ));
            }
            let bytes = response.bytes().await.map_err(|error| error.to_string())?;
            let expected = url.rsplit('/').next().unwrap_or("");
            if !sha1_hex(&bytes).eq_ignore_ascii_case(expected) {
                return Err("El hash SHA-1 de un asset no coincide.".to_string());
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            fs::write(&path, bytes).map_err(|error| error.to_string())?;
            Ok::<(), String>(())
        }
    }))
    .buffer_unordered(12);
    while let Some(result) = pending.next().await {
        result?;
        completed += 1;
        emit_progress(
            app,
            "descargando",
            "DESCARGANDO ASSETS...",
            Some((completed as u32 * 100) / asset_total as u32),
        );
    }

    let game_assets = if base_profile
        .pointer("/assetIndex/virtual")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Some(assets_root.join("virtual").join(asset_index_id))
    } else if base_profile
        .pointer("/assetIndex/map_to_resources")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Some(assets_root.join("resources"))
    } else {
        None
    };
    if let Some(game_assets) = game_assets {
        fs::create_dir_all(&game_assets).map_err(|error| error.to_string())?;
        for (name, object) in objects {
            let Some(hash) = object.get("hash").and_then(Value::as_str) else {
                continue;
            };
            let Some(prefix) = hash.get(..2) else {
                continue;
            };
            let source = assets_root.join("objects").join(prefix).join(hash);
            let Some(destination) = path_in_root(&game_assets, name) else {
                continue;
            };
            if destination.exists() {
                continue;
            }
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            if fs::hard_link(&source, &destination).is_err() {
                fs::copy(&source, &destination).map_err(|error| error.to_string())?;
            }
        }
        if let Some(object) = effective_profile.as_object_mut() {
            object.insert(
                "bardoGameAssets".to_string(),
                json!(game_assets.to_string_lossy()),
            );
        }
    }

    if let Some(logging) = base_profile
        .get("logging")
        .and_then(|logging| logging.get("client"))
    {
        if let Some(file) = logging.get("file") {
            let id = file.get("id").and_then(Value::as_str).unwrap_or("");
            let url = file.get("url").and_then(Value::as_str).unwrap_or("");
            if !id.is_empty() && !url.is_empty() {
                let safe_id = Path::new(id)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| *name == id)
                    .ok_or_else(|| "El nombre del archivo de logging no es válido.".to_string())?;
                let logging_file = assets_root.join("log_configs").join(safe_id);
                download_cached(
                    url,
                    &logging_file,
                    file.get("sha1").and_then(Value::as_str),
                    "No se pudo descargar la configuración de logging",
                )
                .await?;
                if let Some(object) = effective_profile.as_object_mut() {
                    object.insert(
                        "bardoLoggingPath".to_string(),
                        json!(logging_file.to_string_lossy()),
                    );
                }
            }
        }
    }

    let main_class = effective_profile
        .get("mainClass")
        .and_then(Value::as_str)
        .ok_or_else(|| "El perfil de Minecraft no indica la clase principal.".to_string())?
        .to_string();
    Ok((
        base_profile,
        effective_profile,
        client_jar,
        assets_root,
        classpath,
        main_class,
    ))
}

async fn refresh_microsoft_auth(app: &tauri::AppHandle) -> Result<Value, String> {
    let session = {
        let current = config();
        current.microsoft_session.clone()
    }
    .ok_or_else(|| {
        "La sesión Microsoft no está disponible. Inicia sesión nuevamente.".to_string()
    })?;
    let refresh_token = session
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "La sesión Microsoft expiró. Inicia sesión nuevamente.".to_string())?;
    let client = reqwest::Client::new();
    let response = client
        .post(MICROSOFT_TOKEN_URL)
        .form(&[
            ("client_id", MICROSOFT_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("redirect_uri", MICROSOFT_REDIRECT_URI),
            ("scope", "XboxLive.signin offline_access"),
        ])
        .send()
        .await
        .map_err(|error| format!("No se pudo renovar la sesión Microsoft: {error}"))?;
    if !response.status().is_success() {
        return Err(provider_http_error(response, "No se pudo renovar la sesión Microsoft").await);
    }
    let token = response
        .json::<Value>()
        .await
        .map_err(|error| format!("Microsoft devolvió una respuesta inválida: {error}"))?;
    let microsoft_token = token
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Microsoft no devolvió un token de acceso.".to_string())?;
    let rotated_refresh_token = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(refresh_token)
        .to_string();
    let (profile, minecraft_token, xuid) = authenticate_minecraft(&client, microsoft_token).await?;
    let username = profile
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Microsoft no devolvió un perfil de Minecraft.".to_string())?
        .to_string();
    let uuid = profile
        .get("id")
        .and_then(Value::as_str)
        .map(format_minecraft_uuid)
        .ok_or_else(|| "Microsoft no devolvió el UUID de Minecraft.".to_string())?;
    {
        let mut current = config();
        current.nick = Some(username);
        current.tipo_cuenta = Some("microsoft".to_string());
        current.uuid = Some(uuid);
        current.microsoft_session = Some(json!({
            "refreshToken": rotated_refresh_token,
            "accessToken": minecraft_token,
            "xuid": xuid
        }));
    }
    save_config(app)?;
    let current = config();
    Ok(json!({
        "name": current.nick,
        "uuid": current.uuid,
        "accessToken": minecraft_token,
        "xuid": xuid,
        "userType": "msa"
    }))
}

fn game_auth(app: &tauri::AppHandle) -> Result<Value, String> {
    let snapshot = {
        let current = config();
        current.clone()
    };
    let username = snapshot
        .nick
        .ok_or_else(|| "Debes iniciar sesión antes de lanzar el juego.".to_string())?;
    if snapshot.tipo_cuenta.as_deref() == Some("microsoft") {
        return Err("La sesión oficial debe renovarse antes de lanzar Minecraft.".to_string());
    }
    let uuid = snapshot.uuid.unwrap_or_else(|| offline_uuid(&username));
    let _ = app;
    Ok(json!({
        "name": username,
        "uuid": uuid,
        "accessToken": "0",
        "xuid": "",
        "userType": "legacy"
    }))
}

fn expand_argument(argument: &str, replacements: &HashMap<&str, String>) -> String {
    replacements
        .iter()
        .fold(argument.to_string(), |expanded, (key, value)| {
            expanded.replace(&format!("${{{key}}}"), value)
        })
}

fn metadata_arguments(
    value: &Value,
    key: &str,
    replacements: &HashMap<&str, String>,
) -> Vec<String> {
    let Some(arguments) = value
        .pointer(&format!("/arguments/{key}"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for argument in arguments {
        let (rules, value) = if let Some(object) = argument.as_object() {
            (object.get("rules"), object.get("value"))
        } else {
            (None, Some(argument))
        };
        if rules.is_some() && !rules_allow(argument) {
            continue;
        }
        match value {
            Some(Value::String(value)) => result.push(expand_argument(value, replacements)),
            Some(Value::Array(values)) => {
                result.extend(
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|value| expand_argument(value, replacements)),
                );
            }
            _ => {}
        }
    }
    result
}

fn build_game_arguments(
    base_profile: &Value,
    effective_profile: &Value,
    minecraft_version: &str,
    game_directory: &Path,
    assets_root: &Path,
    natives_directory: &Path,
    classpath: &[PathBuf],
    auth: &Value,
    ram_gb: f64,
) -> Vec<String> {
    let asset_index = base_profile
        .pointer("/assetIndex/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let username = auth.get("name").and_then(Value::as_str).unwrap_or("");
    let uuid = auth.get("uuid").and_then(Value::as_str).unwrap_or("");
    let token = auth
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("0");
    let xuid = auth.get("xuid").and_then(Value::as_str).unwrap_or("");
    let user_type = auth
        .get("userType")
        .and_then(Value::as_str)
        .unwrap_or("legacy");
    let classpath_value = classpath
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(";");
    let mut replacements = HashMap::new();
    replacements.insert(
        "natives_directory",
        natives_directory.to_string_lossy().to_string(),
    );
    replacements.insert("launcher_name", "BardoClient".to_string());
    replacements.insert("launcher_version", "1.0.0".to_string());
    replacements.insert("classpath", classpath_value);
    replacements.insert("classpath_separator", ";".to_string());
    replacements.insert("library_directory", "libraries".to_string());
    replacements.insert("auth_player_name", username.to_string());
    replacements.insert("version_name", minecraft_version.to_string());
    replacements.insert(
        "game_directory",
        game_directory.to_string_lossy().to_string(),
    );
    replacements.insert("assets_root", assets_root.to_string_lossy().to_string());
    replacements.insert(
        "game_assets",
        effective_profile
            .get("bardoGameAssets")
            .and_then(Value::as_str)
            .unwrap_or_else(|| assets_root.to_str().unwrap_or(""))
            .to_string(),
    );
    replacements.insert("assets_index_name", asset_index.to_string());
    replacements.insert(
        "path",
        effective_profile
            .get("bardoLoggingPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    );
    replacements.insert("auth_uuid", uuid.to_string());
    replacements.insert("auth_access_token", token.to_string());
    replacements.insert("user_type", user_type.to_string());
    replacements.insert(
        "version_type",
        base_profile
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("release")
            .to_string(),
    );
    replacements.insert("auth_xuid", xuid.to_string());
    replacements.insert("user_properties", "{}".to_string());
    replacements.insert("clientid", MICROSOFT_CLIENT_ID.to_string());
    replacements.insert("auth_session", token.to_string());
    replacements.insert("resolution_width", "1280".to_string());
    replacements.insert("resolution_height", "720".to_string());
    replacements.insert("quickPlayPath", "".to_string());
    replacements.insert("quickPlaySingleplayer", "".to_string());
    replacements.insert("quickPlayMultiplayer", "".to_string());
    replacements.insert("quickPlayRealms", "".to_string());

    let mut args = vec![
        format!("-Xms{}M", ((ram_gb * 1024.0).round() as u64).min(512)),
        format!("-Xmx{}M", (ram_gb * 1024.0).round() as u64),
    ];
    let mut jvm = metadata_arguments(effective_profile, "jvm", &replacements);
    if !jvm
        .iter()
        .any(|argument| argument == "-cp" || argument == "-classpath")
    {
        jvm.extend([
            "-Djava.library.path=${natives_directory}".to_string(),
            "-cp".to_string(),
            "${classpath}".to_string(),
        ]);
        jvm = jvm
            .iter()
            .map(|argument| expand_argument(argument, &replacements))
            .collect();
    }
    args.extend(jvm);
    args.push(
        effective_profile
            .get("mainClass")
            .and_then(Value::as_str)
            .unwrap_or("net.minecraft.client.main.Main")
            .to_string(),
    );
    let modern = metadata_arguments(effective_profile, "game", &replacements);
    if !modern.is_empty() {
        args.extend(modern);
    } else if let Some(legacy) = effective_profile
        .get("minecraftArguments")
        .and_then(Value::as_str)
    {
        args.extend(
            legacy
                .split_whitespace()
                .map(|argument| expand_argument(argument, &replacements)),
        );
    } else {
        args.extend([
            "--username".to_string(),
            username.to_string(),
            "--version".to_string(),
            minecraft_version.to_string(),
            "--gameDir".to_string(),
            game_directory.to_string_lossy().to_string(),
            "--assetsDir".to_string(),
            assets_root.to_string_lossy().to_string(),
            "--assetIndex".to_string(),
            asset_index.to_string(),
            "--uuid".to_string(),
            uuid.to_string(),
            "--accessToken".to_string(),
            token.to_string(),
            "--userType".to_string(),
            user_type.to_string(),
        ]);
    }
    args
}

#[tauri::command]
async fn pizarra_leer_remota() -> Result<Value, String> {
    let response = reqwest::Client::new()
        .get(MANIFEST_URL)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|error| format!("No se pudo obtener el manifiesto remoto: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "No se pudo obtener el manifiesto remoto. Estado HTTP {}.",
            response.status()
        ));
    }
    let manifest = response
        .json::<Value>()
        .await
        .map_err(|error| format!("El manifiesto remoto no es JSON válido: {error}"))?;
    let servers = normalize_catalog(&manifest)?;
    Ok(json!({ "servidores": servers, "origen": "remoto" }))
}

#[tauri::command]
fn config_guardar_nick(app: tauri::AppHandle, nick: String) -> Result<Value, String> {
    if !nick
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
        || !(3..=16).contains(&nick.len())
    {
        return Err("Nick inválido.".to_string());
    }
    {
        let mut config = config();
        config.nick = Some(nick.clone());
        config.tipo_cuenta = Some("offline".to_string());
        config.uuid = Some(offline_uuid(&nick));
        config.microsoft_session = None;
    }
    save_config(&app)?;
    Ok(json!({ "ok": true, "username": nick }))
}

#[tauri::command]
fn config_obtener_perfil(app: tauri::AppHandle) -> Result<Value, String> {
    load_config(&app);
    let config = config();
    Ok(json!({
        "nick": config.nick,
        "tipoCuenta": config.tipo_cuenta,
        "uuid": config.uuid,
        "ram": config.ram,
        "fullscreen": config.fullscreen
    }))
}

#[tauri::command]
fn config_guardar_ram(app: tauri::AppHandle, ram: f64) -> Result<Value, String> {
    if !ram.is_finite() || !(0.5..=16.0).contains(&ram) {
        return Err("La RAM debe estar entre 0.5 y 16 GB.".to_string());
    }
    let ram = (ram * 10.0).round() / 10.0;
    {
        let mut config = config();
        config.ram = ram;
    }
    save_config(&app)?;
    Ok(json!({ "ok": true, "ram": ram }))
}

#[tauri::command]
fn config_obtener_ajustes(app: tauri::AppHandle) -> Result<Value, String> {
    load_config(&app);
    let config = config();
    Ok(json!({
        "ram": config.ram,
        "fullscreen": config.fullscreen,
        "ramMinima": 0.5,
        "ramMaxima": 16.0,
        "ramTotal": 16.0
    }))
}

#[tauri::command]
fn config_guardar_fullscreen(app: tauri::AppHandle, fullscreen: bool) -> Result<Value, String> {
    {
        let mut config = config();
        config.fullscreen = fullscreen;
    }
    save_config(&app)?;
    Ok(json!({ "ok": true, "fullscreen": fullscreen }))
}

fn microsoft_authorization_url() -> Result<tauri::Url, String> {
    let mut url = tauri::Url::parse(MICROSOFT_AUTHORIZE_URL)
        .map_err(|error| format!("URL de autorización Microsoft inválida: {error}"))?;
    url.query_pairs_mut()
        .append_pair("client_id", MICROSOFT_CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", MICROSOFT_REDIRECT_URI)
        .append_pair("scope", "XboxLive.signin offline_access")
        .append_pair("prompt", "select_account");
    Ok(url)
}

fn microsoft_redirect_result(url: &tauri::Url) -> Option<Result<String, String>> {
    if url.scheme() != "https"
        || url.host_str() != Some("login.live.com")
        || url.path() != "/oauth20_desktop.srf"
    {
        return None;
    }
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    if let Some(error) = query.get("error") {
        let description = query
            .get("error_description")
            .map(String::as_str)
            .unwrap_or("Microsoft rechazó la autorización.");
        return Some(Err(format!("{error}: {description}")));
    }
    Some(
        query
            .get("code")
            .filter(|code| !code.trim().is_empty())
            .cloned()
            .ok_or_else(|| "Microsoft no devolvió el código de autorización.".to_string()),
    )
}

async fn microsoft_authorization_code(app: &tauri::AppHandle) -> Result<String, String> {
    let authorize_url = microsoft_authorization_url()?;
    let (code_sender, code_receiver) = tokio::sync::oneshot::channel();
    let code_sender = std::sync::Arc::new(Mutex::new(Some(code_sender)));
    let callback_app = app.clone();
    let builder =
        WebviewWindowBuilder::new(app, "microsoft-oauth", WebviewUrl::External(authorize_url))
            .title("Iniciar sesión con Microsoft")
            .inner_size(500.0, 700.0)
            .resizable(false)
            .center()
            .on_navigation(move |url| {
                let Some(result) = microsoft_redirect_result(url) else {
                    return true;
                };
                let sender = code_sender
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(sender) = sender {
                    if let Err(result) = sender.send(result) {
                        eprintln!("[Bardo] No se pudo recibir el resultado OAuth: {result:?}");
                    }
                }
                if let Some(window) = callback_app.get_webview_window("microsoft-oauth") {
                    if let Err(error) = window.close() {
                        eprintln!("[Bardo] No se pudo cerrar la ventana OAuth: {error}");
                    }
                }
                false
            });
    let builder = if let Some(parent) = app.get_webview_window("main") {
        builder
            .parent(&parent)
            .map_err(|error| format!("No se pudo asociar la ventana OAuth: {error}"))?
    } else {
        builder
    };
    builder
        .build()
        .map_err(|error| format!("No se pudo abrir la ventana OAuth de Microsoft: {error}"))?;

    let result = tokio::time::timeout(std::time::Duration::from_secs(300), code_receiver).await;
    if let Some(window) = app.get_webview_window("microsoft-oauth") {
        if let Err(error) = window.close() {
            eprintln!("[Bardo] No se pudo cerrar la ventana OAuth: {error}");
        }
    }
    match result {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("Se cerró la ventana de inicio de sesión Microsoft.".to_string()),
        Err(_) => Err("El inicio de sesión Microsoft expiró.".to_string()),
    }
}

async fn provider_http_error(response: reqwest::Response, provider: &str) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let detail = provider_error_detail(&body);
    match detail {
        Some(detail) => format!("{provider} (HTTP {status}): {detail}"),
        None => format!("{provider} (HTTP {status})."),
    }
}

fn provider_error_detail(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body).ok().and_then(|value| {
        let detail = ["error_description", "message", "Message", "error"]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
            .map(str::to_owned);
        detail.or_else(|| {
            value
                .get("XErr")
                .and_then(Value::as_i64)
                .map(|code| format!("Código de error XSTS: {code}"))
        })
    })
}

async fn microsoft_oauth_login(app: &tauri::AppHandle) -> Result<Value, String> {
    let client = reqwest::Client::new();
    let code = microsoft_authorization_code(app).await?;
    let token_response = client
        .post(MICROSOFT_TOKEN_URL)
        .form(&[
            ("client_id", MICROSOFT_CLIENT_ID),
            ("code", code.as_str()),
            ("grant_type", "authorization_code"),
            ("redirect_uri", MICROSOFT_REDIRECT_URI),
            ("scope", "XboxLive.signin offline_access"),
        ])
        .send()
        .await
        .map_err(|error| format!("No se pudo canjear el código Microsoft: {error}"))?;
    if !token_response.status().is_success() {
        return Err(
            provider_http_error(token_response, "Microsoft rechazó el canje del código").await,
        );
    }
    let token = token_response
        .json::<Value>()
        .await
        .map_err(|error| format!("Microsoft devolvió una respuesta de token inválida: {error}"))?;
    let microsoft_access_token = token
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| {
            provider_error_detail(&token.to_string())
                .unwrap_or_else(|| "Microsoft no devolvió un token de acceso.".to_string())
        })?;
    let refresh_token = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "Microsoft no proporcionó un token de renovación.".to_string())?
        .to_string();
    let (profile, mc_access_token, xuid) =
        authenticate_minecraft(&client, microsoft_access_token).await?;
    let username = profile
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Microsoft no devolvió un perfil de Minecraft.".to_string())?
        .to_string();
    let uuid = profile
        .get("id")
        .and_then(Value::as_str)
        .map(format_minecraft_uuid)
        .ok_or_else(|| "Microsoft no devolvió el UUID de Minecraft.".to_string())?;
    {
        let mut config = config();
        config.nick = Some(username.clone());
        config.tipo_cuenta = Some("microsoft".to_string());
        config.uuid = Some(uuid);
        config.microsoft_session = Some(json!({
            "refreshToken": refresh_token,
            "accessToken": mc_access_token,
            "xuid": xuid
        }));
    }
    save_config(app)?;
    Ok(json!({ "ok": true, "username": username }))
}

async fn authenticate_minecraft(
    client: &reqwest::Client,
    microsoft_access_token: &str,
) -> Result<(Value, String, String), String> {
    let xbox_response = client
        .post("https://user.auth.xboxlive.com/user/authenticate")
        .json(&json!({
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": format!("d={microsoft_access_token}")
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT"
        }))
        .send()
        .await
        .map_err(|error| format!("No se pudo autenticar Xbox Live: {error}"))?;
    if !xbox_response.status().is_success() {
        return Err(provider_http_error(xbox_response, "Xbox Live rechazó la autenticación").await);
    }
    let xbox = xbox_response
        .json::<Value>()
        .await
        .map_err(|error| format!("Xbox Live devolvió una respuesta inválida: {error}"))?;
    let xbox_token = xbox
        .get("Token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Xbox Live no devolvió un token.".to_string())?;
    let user_hash = xbox
        .pointer("/DisplayClaims/xui/0/uhs")
        .and_then(Value::as_str)
        .ok_or_else(|| "Xbox Live no devolvió el identificador de usuario.".to_string())?;

    let xsts_response = client
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .json(&json!({
            "Properties": { "SandboxId": "RETAIL", "UserTokens": [xbox_token] },
            "RelyingParty": "rp://api.minecraftservices.com/",
            "TokenType": "JWT"
        }))
        .send()
        .await
        .map_err(|error| format!("No se pudo validar Xbox XSTS: {error}"))?;
    if !xsts_response.status().is_success() {
        return Err(provider_http_error(
            xsts_response,
            "Xbox XSTS rechazó la cuenta. Comprueba que el perfil Xbox esté configurado",
        )
        .await);
    }
    let xsts = xsts_response
        .json::<Value>()
        .await
        .map_err(|error| format!("Xbox XSTS devolvió una respuesta inválida: {error}"))?;
    let xsts_token = xsts
        .get("Token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Xbox XSTS no devolvió un token.".to_string())?;
    let xuid = xsts
        .pointer("/DisplayClaims/xui/0/xid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let minecraft_login = client
        .post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&json!({
            "identityToken": format!("XBL3.0 x={user_hash};{xsts_token}")
        }))
        .send()
        .await
        .map_err(|error| format!("No se pudo autenticar Minecraft: {error}"))?;
    if !minecraft_login.status().is_success() {
        return Err(
            provider_http_error(minecraft_login, "Minecraft rechazó la autenticación").await,
        );
    }
    let minecraft_auth = minecraft_login
        .json::<Value>()
        .await
        .map_err(|error| format!("Minecraft devolvió una respuesta inválida: {error}"))?;
    let access_token = minecraft_auth
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Minecraft no devolvió un token de acceso.".to_string())?
        .to_string();

    let entitlements = client
        .get("https://api.minecraftservices.com/entitlements/mcstore")
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|error| format!("No se pudieron verificar los permisos de Minecraft: {error}"))?;
    if !entitlements.status().is_success() {
        return Err(provider_http_error(
            entitlements,
            "No se pudo verificar la licencia de Minecraft",
        )
        .await);
    }
    let entitlements = entitlements
        .json::<Value>()
        .await
        .map_err(|error| format!("Minecraft devolvió permisos inválidos: {error}"))?;
    if !entitlements
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        return Err("La cuenta Microsoft no tiene Minecraft Java disponible.".to_string());
    }

    let profile_response = client
        .get("https://api.minecraftservices.com/minecraft/profile")
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|error| format!("No se pudo consultar el perfil de Minecraft: {error}"))?;
    if !profile_response.status().is_success() {
        return Err(provider_http_error(
            profile_response,
            "No se encontró un perfil de Minecraft Java para esta cuenta",
        )
        .await);
    }
    let profile = profile_response
        .json::<Value>()
        .await
        .map_err(|error| format!("Minecraft devolvió un perfil inválido: {error}"))?;
    Ok((profile, access_token, xuid))
}

fn format_minecraft_uuid(uuid: &str) -> String {
    let compact = uuid.replace('-', "");
    if compact.len() != 32
        || !compact
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return uuid.to_string();
    }
    format!(
        "{}-{}-{}-{}-{}",
        &compact[0..8],
        &compact[8..12],
        &compact[12..16],
        &compact[16..20],
        &compact[20..32]
    )
}

#[tauri::command]
fn auth_cerrar_sesion(app: tauri::AppHandle) -> Result<Value, String> {
    {
        let mut config = config();
        config.nick = None;
        config.tipo_cuenta = None;
        config.uuid = None;
        config.microsoft_session = None;
    }
    save_config(&app)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn auth_microsoft(app: tauri::AppHandle) -> Result<Value, String> {
    let _operation = OperationFlag::acquire(&MICROSOFT_LOGIN_RUNNING)
        .map_err(|_| "Ya hay un inicio de sesión Microsoft en curso.".to_string())?;
    microsoft_oauth_login(&app).await
}

#[tauri::command]
fn cliente_reparar_archivos(app: tauri::AppHandle) -> Value {
    let Ok(base) = base_data_dir(&app) else {
        return json!({ "ok": false, "error": "No se pudo resolver la carpeta de datos." });
    };
    if let Err(error) = fs::remove_dir_all(base.join("runtime")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return json!({ "ok": false, "error": error.to_string() });
        }
    }
    let instances = base.join("instances");
    if let Ok(entries) = fs::read_dir(instances) {
        for entry in entries.flatten() {
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                let _ = fs::remove_file(entry.path().join("estado-instalacion.json"));
            }
        }
    }
    json!({ "ok": true })
}

#[tauri::command]
fn instancia_verificar_estado(app: tauri::AppHandle, datos: Option<Value>) -> Value {
    let instance = match normalized_instance_from_payload(datos) {
        Ok(instance) => instance,
        Err(error) => return json!({ "estado": "no-instalado", "error": error }),
    };
    let id = instance.get("id").and_then(Value::as_str).unwrap_or("");
    let instance_directory = match instance_dir(&app, id) {
        Ok(path) => path,
        Err(error) => return json!({ "estado": "no-instalado", "error": error }),
    };
    let game_directory = instance_directory.join(".minecraft");
    if !instance_directory.is_dir() || !game_directory.is_dir() {
        return json!({ "estado": "no-instalado" });
    }
    let state_path = match state_path(&app, id) {
        Ok(path) => path,
        Err(error) => return json!({ "estado": "no-instalado", "error": error }),
    };
    let Ok(bytes) = fs::read(&state_path) else {
        return json!({ "estado": "no-instalado" });
    };
    let Ok(state) = serde_json::from_slice::<Value>(&bytes) else {
        return json!({ "estado": "no-instalado" });
    };

    let expected_fingerprint = fingerprint_instance(&instance);
    let actual_fingerprint = state.get("huella").and_then(Value::as_str);
    let expected_fingerprint_text =
        serde_json::to_string(&expected_fingerprint).unwrap_or_default();
    if actual_fingerprint != Some(expected_fingerprint_text.as_str()) {
        return json!({ "estado": "desactualizado" });
    }

    if let Some(files) = instance.get("files").and_then(Value::as_array) {
        for file in files {
            let relative = file.get("path").and_then(Value::as_str).unwrap_or("");
            let Some(destination) = path_in_root(&game_directory, relative) else {
                return json!({ "estado": "desactualizado" });
            };
            if !mod_file_is_valid(&destination, file) {
                return json!({ "estado": "desactualizado" });
            }
        }
    }

    let manifest_override = instance
        .get("overridesHash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !manifest_override.is_empty() {
        let applied_override = state
            .get("overridesHash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if applied_override != manifest_override {
            return json!({ "estado": "desactualizado" });
        }
    }

    json!({ "estado": "listo" })
}

#[tauri::command]
async fn instancia_instalar(app: tauri::AppHandle, datos: Option<Value>) -> Value {
    let _operation = match OperationFlag::acquire(&INSTALL_RUNNING) {
        Ok(operation) => operation,
        Err(error) => return json!({ "ok": false, "error": error }),
    };
    if GAME_RUNNING.load(Ordering::SeqCst) {
        return json!({ "ok": false, "error": "Cierra el juego antes de instalar una instancia." });
    }
    let instance = match normalized_instance_from_payload(datos) {
        Ok(instance) => instance,
        Err(error) => return json!({ "ok": false, "error": error }),
    };
    let id = instance
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    {
        let config = config();
        if config.nick.is_none() {
            return json!({
                "ok": false,
                "error": "Debes iniciar sesión antes de instalar la instancia."
            });
        }
    }

    emit_progress(&app, "preparando", "PREPARANDO INSTALACIÓN...", None);
    let mc_version = instance
        .get("versionMinecraft")
        .and_then(Value::as_str)
        .unwrap_or("");

    if let Err(error) = resolver_java_para_minecraft(&app, mc_version).await {
        emit_progress(&app, "error", "NO SE PUDO INSTALAR.", None);
        return json!({ "ok": false, "error": error });
    }
    let loader = instance
        .get("cargadorMods")
        .and_then(Value::as_str)
        .unwrap_or("vanilla");
    if !matches!(loader, "vanilla" | "fabric") {
        emit_progress(&app, "error", "NO SE PUDO INSTALAR.", None);
        return json!({
            "ok": false,
            "error": format!("El cargador {loader} todavía no está disponible en el motor Rust.")
        });
    }
    let runtime = match base_data_dir(&app) {
        Ok(base) => base.join("runtime"),
        Err(error) => return json!({ "ok": false, "error": error }),
    };
    if let Err(error) = ensure_minecraft_files(
        &app,
        &runtime,
        mc_version,
        loader,
        instance
            .get("versionLoader")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .await
    {
        emit_progress(&app, "error", "NO SE PUDO INSTALAR.", None);
        return json!({ "ok": false, "error": error });
    }

    let instance_directory = match instance_dir(&app, &id) {
        Ok(directory) => directory,
        Err(error) => return json!({ "ok": false, "error": error }),
    };
    let game_directory = instance_directory.join(".minecraft");
    if let Err(error) = fs::create_dir_all(&game_directory) {
        return json!({ "ok": false, "error": error.to_string() });
    }

    if let Err(error) = sincronizar_mods(&app, &game_directory, &instance).await {
        emit_progress(&app, "error", "NO SE PUDO INSTALAR.", None);
        return json!({ "ok": false, "error": error });
    }

    let mut applied_override = String::new();
    if let Err(error) =
        aplicar_overrides(&app, &game_directory, &instance, &mut applied_override).await
    {
        emit_progress(&app, "error", "NO SE PUDO INSTALAR.", None);
        return json!({ "ok": false, "error": error });
    }

    let fingerprint = fingerprint_instance(&instance);
    let fingerprint_text = match serde_json::to_string(&fingerprint) {
        Ok(value) => value,
        Err(error) => return json!({ "ok": false, "error": error.to_string() }),
    };
    let state = json!({
        "esquema": 1,
        "huella": fingerprint_text,
        "instancia": fingerprint,
        "overridesHash": applied_override,
        "instaladoEn": chrono_like_timestamp()
    });
    if let Err(error) = fs::create_dir_all(&instance_directory) {
        return json!({ "ok": false, "error": error.to_string() });
    }
    let state_file = instance_directory.join("estado-instalacion.json");
    let temporary =
        instance_directory.join(format!(".estado-instalacion-{}.tmp", std::process::id()));
    let state_bytes = match serde_json::to_vec_pretty(&state) {
        Ok(bytes) => bytes,
        Err(error) => return json!({ "ok": false, "error": error.to_string() }),
    };
    if let Err(error) = fs::write(&temporary, state_bytes) {
        return json!({ "ok": false, "error": error.to_string() });
    }
    if let Err(error) = replace_file(&temporary, &state_file) {
        let _ = fs::remove_file(&temporary);
        return json!({ "ok": false, "error": error.to_string() });
    }

    let info = format!(
        "Nombre: {}\r\nID: {}\r\nVersión: {}\r\nCargador: {}\r\n",
        instance
            .get("nombre")
            .and_then(Value::as_str)
            .unwrap_or(&id),
        id,
        mc_version,
        instance
            .get("cargadorMods")
            .and_then(Value::as_str)
            .unwrap_or("vanilla")
    );
    let _ = fs::write(instance_directory.join("info.txt"), info);

    emit_progress(&app, "instalado", "JUGAR", None);
    json!({ "ok": true, "estado": "listo" })
}

#[tauri::command]
async fn juego_lanzar(app: tauri::AppHandle, datos: Option<Value>) -> Value {
    let operation = match OperationFlag::acquire(&GAME_RUNNING) {
        Ok(operation) => operation,
        Err(error) => return json!({ "ok": false, "error": error }),
    };
    if INSTALL_RUNNING.load(Ordering::SeqCst) {
        return json!({ "ok": false, "error": "Espera a que termine la instalación antes de jugar." });
    }
    let instance = match normalized_instance_from_payload(datos.clone()) {
        Ok(instance) => instance,
        Err(error) => return json!({ "ok": false, "error": error }),
    };
    let state =
        instancia_verificar_estado(app.clone(), Some(json!({ "instancia": instance.clone() })));
    if state.get("estado").and_then(Value::as_str) != Some("listo") {
        return json!({
            "ok": false,
            "error": "La instancia debe instalarse o actualizarse antes de jugar."
        });
    }
    let snapshot = {
        let current = config();
        current.clone()
    };
    if snapshot.nick.is_none() {
        return json!({
            "ok": false,
            "error": "Debes iniciar sesión antes de lanzar el juego."
        });
    }
    emit_progress(&app, "preparando", "PREPARANDO JUEGO...", None);
    let id = instance
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mc_version = instance
        .get("versionMinecraft")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let loader = instance
        .get("cargadorMods")
        .and_then(Value::as_str)
        .unwrap_or("vanilla")
        .to_string();
    let requested_loader = instance
        .get("versionLoader")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !matches!(loader.as_str(), "vanilla" | "fabric") {
        return json!({
            "ok": false,
            "error": format!("El cargador {loader} todavía no está disponible en el motor Rust.")
        });
    }
    let result = async {
        let base = base_data_dir(&app)?;
        let runtime = base.join("runtime");
        let java = resolver_java_para_minecraft(&app, &mc_version).await?;
        let (base_profile, effective_profile, _client_jar, assets_root, classpath, main_class) =
            ensure_minecraft_files(&app, &runtime, &mc_version, &loader, &requested_loader).await?;
        let auth = if snapshot.tipo_cuenta.as_deref() == Some("microsoft") {
            refresh_microsoft_auth(&app).await?
        } else {
            game_auth(&app)?
        };
        let game_directory = instance_dir(&app, &id)?.join(".minecraft");
        let natives_directory = runtime.join("versions").join(&mc_version).join("natives");
        let version_name = effective_profile
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&mc_version)
            .to_string();
        let mut args = build_game_arguments(
            &base_profile,
            &effective_profile,
            &version_name,
            &game_directory,
            &assets_root,
            &natives_directory,
            &classpath,
            &auth,
            snapshot.ram,
        );
        if snapshot.fullscreen && !args.iter().any(|argument| argument == "--fullscreen") {
            args.push("--fullscreen".to_string());
        }
        if !args.iter().any(|argument| argument == &main_class) {
            if let Some(index) = args
                .iter()
                .position(|argument| argument == "net.minecraft.client.main.Main")
            {
                args[index] = main_class;
            }
        }
        let mut command = Command::new(&java);
        command.args(&args).current_dir(&game_directory);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("No se pudo iniciar Java: {error}"))?;
        let pid = child.id();
        if let Some(window) = app.get_webview_window("main") {
            if let Err(error) = window.hide() {
                eprintln!("[Bardo] No se pudo ocultar la ventana del launcher: {error}");
            }
        }
        emit_progress(&app, "iniciado", "EN EJECUCIÓN", None);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_reader = stdout.map(|output| {
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(output);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok() {
                    line.clear();
                }
            })
        });
        let stderr_reader = stderr.map(|output| {
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(output);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok() {
                    line.clear();
                }
            })
        });
        let monitor_app = app.clone();
        std::thread::spawn(move || {
            monitor_game_process(&monitor_app, child, stdout_reader, stderr_reader);
        });
        Ok::<u32, String>(pid)
    }
    .await;

    match result {
        Ok(pid) => {
            std::mem::forget(operation);
            json!({
                "ok": true,
                "pid": pid,
                "instanciaId": id,
                "cargadorMods": loader
            })
        }
        Err(error) => {
            emit_progress(&app, "error", "NO SE PUDO INICIAR EL JUEGO.", None);
            json!({ "ok": false, "error": error })
        }
    }
}

fn monitor_game_process(
    app: &tauri::AppHandle,
    mut child: Child,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
) {
    let result = child.wait();
    if let Some(reader) = stdout_reader {
        let _ = reader.join();
    }
    if let Some(reader) = stderr_reader {
        let _ = reader.join();
    }
    GAME_RUNNING.store(false, Ordering::SeqCst);
    let status = match result {
        Ok(status) if status.success() => {
            emit_progress(
                app,
                "cerrado",
                "JUGAR",
                status.code().map(|code| code as u32),
            );
            status.code().map(|code| code as u32)
        }
        Ok(status) => {
            emit_progress(
                app,
                "error",
                "EL JUEGO SE CERRÓ CON ERROR.",
                status.code().map(|code| code as u32),
            );
            status.code().map(|code| code as u32)
        }
        Err(error) => {
            eprintln!("[Bardo] No se pudo esperar al proceso de Minecraft: {error}");
            emit_progress(app, "error", "EL JUEGO SE CERRÓ CON ERROR.", None);
            None
        }
    };
    let _ = status;
    if let Some(window) = app.get_webview_window("main") {
        if let Err(error) = window.show() {
            eprintln!("[Bardo] No se pudo mostrar la ventana del launcher: {error}");
        } else if let Err(error) = window.set_focus() {
            eprintln!("[Bardo] No se pudo enfocar la ventana del launcher: {error}");
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            pizarra_leer_remota,
            config_guardar_nick,
            config_obtener_perfil,
            config_guardar_ram,
            config_obtener_ajustes,
            config_guardar_fullscreen,
            auth_cerrar_sesion,
            auth_microsoft,
            cliente_reparar_archivos,
            instancia_verificar_estado,
            instancia_instalar,
            juego_lanzar
        ])
        .setup(|app| {
            load_config(app.handle());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running BardoClient");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valida_sesion_microsoft_y_descarta_formatos_antiguos() {
        assert!(validate_microsoft_session(json!({
            "refreshToken": "refresh-token"
        }))
        .is_ok());
        assert!(validate_microsoft_session(json!({
            "refresh_token": "legacy-token"
        }))
        .is_err());
        assert!(validate_microsoft_session(Value::Null).is_err());
    }

    #[test]
    fn construye_oauth_clasico_y_captura_solo_el_redirect_registrado() {
        let authorize_url = microsoft_authorization_url().unwrap();
        assert_eq!(authorize_url.host_str(), Some("login.live.com"));
        assert_eq!(authorize_url.path(), "/oauth20_authorize.srf");
        let query: HashMap<_, _> = authorize_url.query_pairs().into_owned().collect();
        assert_eq!(
            query.get("client_id").map(String::as_str),
            Some(MICROSOFT_CLIENT_ID)
        );
        assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            query.get("redirect_uri").map(String::as_str),
            Some(MICROSOFT_REDIRECT_URI)
        );
        assert_eq!(
            query.get("scope").map(String::as_str),
            Some("XboxLive.signin offline_access")
        );
        assert!(microsoft_redirect_result(
            &"https://example.com/oauth20_desktop.srf?code=abc"
                .parse()
                .unwrap()
        )
        .is_none());
        assert_eq!(
            microsoft_redirect_result(
                &"https://login.live.com/oauth20_desktop.srf?code=abc%2B123"
                    .parse()
                    .unwrap()
            )
            .unwrap()
            .unwrap(),
            "abc+123"
        );
        assert_eq!(
            microsoft_redirect_result(
                &"https://login.live.com/oauth20_desktop.srf?error=access_denied&error_description=Cancelled"
                    .parse()
                    .unwrap()
            )
            .unwrap()
            .unwrap_err(),
            "access_denied: Cancelled"
        );
        assert_eq!(
            provider_error_detail(
                r#"{"error":"invalid_client","error_description":"AADSTS: client disabled"}"#
            )
            .as_deref(),
            Some("AADSTS: client disabled")
        );
        assert_eq!(
            provider_error_detail(r#"{"XErr":2148916233,"Message":""}"#).as_deref(),
            Some("Código de error XSTS: 2148916233")
        );
    }

    #[test]
    fn normaliza_hispaniacraft_y_mantiene_su_estado_activo() {
        let manifest = json!({
            "instancias": [{
                "id": "ins_hispaniacraft_8ced79",
                "nombre": "Hispaniacraft",
                "mcVersion": "26.4.1",
                "loader": "fabric-loader",
                "loaderVersion": "0.20.1",
                "visible": true,
                "files": [{
                    "path": "mods/fabric-api.jar",
                    "download": "https://cdn.modrinth.com/fabric-api.jar",
                    "sha1": "ABC123"
                }]
            }]
        });

        let servers = normalize_catalog(&manifest).expect("catalog should be valid");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["id"], "ins_hispaniacraft_8ced79");
        assert_eq!(servers[0]["nombre"], "Hispaniacraft");
        assert_eq!(servers[0]["activo"], true);
        assert_eq!(servers[0]["cargadorMods"], "fabric");
        assert_eq!(servers[0]["files"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn rechaza_un_manifest_sin_instancias_utilizables() {
        let manifest = json!({
            "instancias": [
                { "id": "", "nombre": "", "mcVersion": "" },
                { "visible": false, "activo": true }
            ]
        });

        assert!(normalize_catalog(&manifest).is_err());
    }

    #[test]
    fn selecciona_java_por_version_de_minecraft() {
        assert_eq!(required_java_for_minecraft("26.4.1"), 25);
        assert_eq!(required_java_for_minecraft("1.21.1"), 21);
        assert_eq!(required_java_for_minecraft("1.20.4"), 17);
        assert_eq!(required_java_for_minecraft("1.17.1"), 16);
        assert_eq!(required_java_for_minecraft("1.16.5"), 8);
    }

    #[test]
    fn calcula_hashes_nativos() {
        let bytes = b"bardo";
        assert_eq!(sha1_hex(bytes).len(), 40);
        assert_eq!(sha512_hex(bytes).len(), 128);
        assert_eq!(sha256_hex(bytes).len(), 64);
    }

    #[test]
    fn genera_uuid_offline_deterministico_con_version_y_variante_validas() {
        let first = offline_uuid("Jugador_1");
        assert_eq!(first, offline_uuid("Jugador_1"));
        assert_ne!(first, offline_uuid("Jugador_2"));
        assert_eq!(first.len(), 36);
        assert_eq!(first.as_bytes()[14], b'3');
        assert!(matches!(first.as_bytes()[19], b'8'..=b'b'));
    }

    #[test]
    fn genera_argumentos_con_ram_classpath_y_credenciales() {
        let base = json!({
            "type": "release",
            "assetIndex": { "id": "assets-test" }
        });
        let effective = json!({
            "id": "fabric-loader-test",
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "arguments": {
                "jvm": ["-Dplayer=${auth_player_name}", "-cp", "${classpath}"],
                "game": [
                    "--username", "${auth_player_name}",
                    "--version", "${version_name}",
                    "--gameDir", "${game_directory}",
                    "--uuid", "${auth_uuid}",
                    "--accessToken", "${auth_access_token}"
                ]
            }
        });
        let auth = json!({
            "name": "Jugador_1",
            "uuid": offline_uuid("Jugador_1"),
            "accessToken": "0",
            "userType": "legacy"
        });
        let arguments = build_game_arguments(
            &base,
            &effective,
            "fabric-loader-test",
            Path::new("C:\\Games\\Bardo"),
            Path::new("C:\\Games\\assets"),
            Path::new("C:\\Games\\natives"),
            &[PathBuf::from("C:\\Games\\client.jar")],
            &auth,
            4.0,
        );
        assert!(arguments.contains(&"-Xmx4096M".to_string()));
        assert!(arguments.contains(&"-Xms512M".to_string()));
        assert!(arguments.contains(&"-cp".to_string()));
        assert!(arguments.contains(&"Jugador_1".to_string()));
        assert!(arguments.contains(&"fabric-loader-test".to_string()));
        assert!(arguments.contains(&"C:\\Games\\Bardo".to_string()));
        assert!(arguments.contains(&"0".to_string()));
        assert!(arguments.contains(&"net.fabricmc.loader.impl.launch.knot.KnotClient".to_string()));
    }

    #[test]
    fn respeta_reglas_de_librerias_para_windows() {
        assert!(rules_allow(&json!({
            "rules": [
                { "action": "disallow", "os": { "name": "osx" } },
                { "action": "allow", "os": { "name": "windows" } }
            ]
        })));
        assert!(!rules_allow(&json!({
            "rules": [{ "action": "allow", "os": { "name": "linux" } }]
        })));
    }

    #[test]
    fn resuelve_coordenadas_maven_con_classifier_y_extension() {
        assert_eq!(
            maven_relative_path("org.example:sample:1.2:natives-windows@zip").unwrap(),
            "org/example/sample/1.2/sample-1.2-natives-windows.zip"
        );
    }
}
