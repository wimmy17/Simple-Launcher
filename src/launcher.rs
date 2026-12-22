//! Version manifest, downloads, natives, assets and the Java child process.

use crate::auth::Session;
use reqwest::blocking::Client;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const RESOURCES_URL: &str = "https://resources.download.minecraft.net";
const OS_NAME: &str = if cfg!(windows) { "windows" } else { "linux" };
const CP_SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };
const WORKERS: usize = 8;

#[derive(Clone)]
pub struct VersionEntry {
    pub id: String,
    pub kind: String,
    url: String,
    sha1: String,
}

pub struct Manifest {
    pub latest_release: String,
    pub versions: Vec<VersionEntry>,
}

pub struct LaunchOptions {
    pub version: VersionEntry,
    pub session: Session,
    pub client_id: String,
    pub ram_mb: u32,
    /// Empty means "find a suitable Java automatically".
    pub java_path: String,
}

struct Download {
    url: String,
    path: PathBuf,
    sha1: String,
}

pub fn fetch_manifest(http: &Client) -> Result<Manifest, String> {
    let json = get_json(http, MANIFEST_URL)?;
    let versions = json["versions"]
        .as_array()
        .ok_or("Version manifest has no version list")?
        .iter()
        .filter_map(|v| {
            Some(VersionEntry {
                id: v["id"].as_str()?.to_owned(),
                kind: v["type"].as_str()?.to_owned(),
                url: v["url"].as_str()?.to_owned(),
                sha1: v["sha1"].as_str()?.to_owned(),
            })
        })
        .filter(|v| v.kind == "release" || v.kind == "snapshot")
        .collect();
    let latest_release = json["latest"]["release"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    Ok(Manifest {
        latest_release,
        versions,
    })
}

pub fn data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mc-launcher")
}

/// Downloads everything the version needs, then starts the game.
pub fn launch(
    http: &Client,
    opts: &LaunchOptions,
    progress: &(dyn Fn(String, f32) + Sync),
) -> Result<Child, String> {
    let root = data_dir();
    let libraries_dir = root.join("libraries");
    let assets_dir = root.join("assets");
    let game_dir = root.join("game");
    fs::create_dir_all(&game_dir)
        .map_err(|e| format!("Cannot create {}: {e}", game_dir.display()))?;

    // Version JSON
    progress("Reading version metadata...".into(), 0.0);
    let id = opts.version.id.as_str();
    let version_dir = safe_join(&root.join("versions"), id)?;
    let json_path = version_dir.join(format!("{id}.json"));
    download(
        http,
        &Download {
            url: opts.version.url.clone(),
            path: json_path.clone(),
            sha1: opts.version.sha1.clone(),
        },
    )?;
    let version = read_json_file(&json_path)?;

    // Fail on a missing Java before downloading hundreds of megabytes.
    let major = version["javaVersion"]["majorVersion"].as_u64().unwrap_or(8) as u32;
    progress(format!("Looking for Java {major}..."), 0.0);
    let java = find_java(major, &opts.java_path)?;

    // Client JAR and libraries
    let client_jar = version_dir.join(format!("{id}.jar"));
    let mut downloads = vec![entry(&version["downloads"]["client"], client_jar.clone())?];
    let mut classpath = Vec::new();
    let mut old_natives = Vec::new();

    for library in version["libraries"]
        .as_array()
        .ok_or("Version has no libraries")?
    {
        if !rules_allow(&library["rules"]) || !arch_allowed(library["name"].as_str().unwrap_or(""))
        {
            continue;
        }
        let artifact = &library["downloads"]["artifact"];
        if let Some(rel) = artifact["path"].as_str() {
            let path = safe_join(&libraries_dir, rel)?;
            classpath.push(path.clone());
            downloads.push(entry(artifact, path)?);
        }
        // Versions before 1.19 ship natives as separate "classifier" JARs.
        if let Some(key) = library["natives"][OS_NAME].as_str() {
            let native = &library["downloads"]["classifiers"][key.replace("${arch}", "64")];
            if let Some(rel) = native["path"].as_str() {
                let path = safe_join(&libraries_dir, rel)?;
                old_natives.push(path.clone());
                downloads.push(entry(native, path)?);
            }
        }
    }
    classpath.push(client_jar);

    // Logging configuration
    let mut log_arg = None;
    let logging = &version["logging"]["client"];
    if let (Some(file_id), Some(argument)) =
        (logging["file"]["id"].as_str(), logging["argument"].as_str())
    {
        let path = safe_join(&assets_dir.join("log_configs"), file_id)?;
        downloads.push(entry(&logging["file"], path.clone())?);
        log_arg = Some(argument.replace("${path}", &path.to_string_lossy()));
    }

    download_all(http, downloads, "Downloading game files", progress)?;

    // Asset index and objects
    let index_info = &version["assetIndex"];
    let index_id = index_info["id"]
        .as_str()
        .ok_or("Version has no asset index")?;
    let index_path = safe_join(&assets_dir.join("indexes"), &format!("{index_id}.json"))?;
    download(http, &entry(index_info, index_path.clone())?)?;
    let index = read_json_file(&index_path)?;
    let objects = index["objects"]
        .as_object()
        .ok_or("Asset index has no objects")?;

    let mut seen = HashSet::new();
    let mut asset_downloads = Vec::new();
    for object in objects.values() {
        let hash = asset_hash(object)?;
        if seen.insert(hash) {
            asset_downloads.push(Download {
                url: format!("{RESOURCES_URL}/{}/{hash}", &hash[..2]),
                path: assets_dir.join("objects").join(&hash[..2]).join(hash),
                sha1: hash.to_owned(),
            });
        }
    }
    download_all(http, asset_downloads, "Downloading assets", progress)?;

    // Very old versions expect assets under their real file names.
    let mut legacy_assets = assets_dir.join("virtual").join(index_id);
    let to_resources = index["map_to_resources"].as_bool() == Some(true);
    if to_resources {
        legacy_assets = game_dir.join("resources");
    }
    if to_resources || index["virtual"].as_bool() == Some(true) {
        progress("Preparing legacy assets...".into(), 1.0);
        for (name, object) in objects {
            let hash = asset_hash(object)?;
            let target = safe_join(&legacy_assets, name)?;
            create_parent(&target)?;
            fs::copy(
                assets_dir.join("objects").join(&hash[..2]).join(hash),
                &target,
            )
            .map_err(|e| format!("Cannot copy asset {name}: {e}"))?;
        }
    }

    progress("Extracting natives...".into(), 1.0);
    let natives_dir = version_dir.join("natives");
    fs::create_dir_all(&natives_dir).map_err(|e| e.to_string())?;
    for jar in &old_natives {
        extract_natives(jar, &natives_dir)?;
    }

    // Command line
    let classpath = classpath
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(CP_SEPARATOR);
    let path_str = |p: &Path| p.to_string_lossy().into_owned();
    let session = &opts.session;
    let vars: HashMap<&str, String> = HashMap::from([
        ("auth_player_name", session.username.clone()),
        ("auth_uuid", session.uuid.clone()),
        ("auth_access_token", session.access_token.clone()),
        (
            "auth_session",
            format!("token:{}:{}", session.access_token, session.uuid),
        ),
        ("auth_xuid", String::new()),
        ("clientid", opts.client_id.clone()),
        ("user_type", "msa".into()),
        ("user_properties", "{}".into()),
        ("version_name", id.to_owned()),
        ("version_type", opts.version.kind.clone()),
        ("game_directory", path_str(&game_dir)),
        ("assets_root", path_str(&assets_dir)),
        ("assets_index_name", index_id.to_owned()),
        ("game_assets", path_str(&legacy_assets)),
        ("natives_directory", path_str(&natives_dir)),
        ("library_directory", path_str(&libraries_dir)),
        ("classpath_separator", CP_SEPARATOR.into()),
        ("classpath", classpath),
        ("launcher_name", "mc-launcher".into()),
        ("launcher_version", env!("CARGO_PKG_VERSION").into()),
    ]);

    let mut args = vec![format!("-Xms512M"), format!("-Xmx{}M", opts.ram_mb)];
    args.extend(log_arg);
    let main_class = version["mainClass"]
        .as_str()
        .ok_or("Version has no main class")?;

    if version["arguments"].is_object() {
        args.extend(expand(&version["arguments"]["jvm"], &vars));
        args.push(main_class.to_owned());
        args.extend(expand(&version["arguments"]["game"], &vars));
    } else {
        // Pre-1.13 format: one string of game arguments, no JVM arguments.
        args.push(substitute(
            "-Djava.library.path=${natives_directory}",
            &vars,
        ));
        args.push("-cp".into());
        args.push(substitute("${classpath}", &vars));
        args.push(main_class.to_owned());
        let legacy = version["minecraftArguments"]
            .as_str()
            .ok_or("Version has no game arguments")?;
        args.extend(legacy.split_whitespace().map(|a| substitute(a, &vars)));
    }

    progress("Starting Minecraft...".into(), 1.0);
    let log = File::create(game_dir.join("launcher-game.log")).map_err(|e| e.to_string())?;
    let mut command = Command::new(&java);
    command
        .args(&args)
        .current_dir(&game_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    hide_console(&mut command);
    command
        .spawn()
        .map_err(|e| format!("Cannot start {}: {e}", java.display()))
}

// ---------- rules and arguments ----------

/// Mojang rule list: no rules means allowed; otherwise the last matching rule wins.
fn rules_allow(rules: &Value) -> bool {
    let Some(rules) = rules.as_array() else {
        return true;
    };
    let mut allowed = false;
    for rule in rules {
        if rule_matches(rule) {
            allowed = rule["action"] == "allow";
        }
    }
    allowed
}

fn rule_matches(rule: &Value) -> bool {
    let os = &rule["os"];
    if os["name"].as_str().is_some_and(|name| name != OS_NAME) {
        return false;
    }
    if os["arch"].as_str().is_some_and(|arch| arch != "x86_64") {
        return false;
    }
    // OS-version-specific tweaks are optional; skip them.
    if !os["version"].is_null() || !os["versionRange"].is_null() {
        return false;
    }
    // This launcher enables no optional features (demo, custom resolution, quick play).
    rule["features"]
        .as_object()
        .is_none_or(|features| features.values().all(|wanted| wanted == false))
}

/// Rules only name the OS, so ARM and 32-bit natives must be dropped by classifier.
fn arch_allowed(maven_name: &str) -> bool {
    match maven_name.split(':').nth(3) {
        Some(c) => !(c.contains("arm") || c.contains("aarch") || c.ends_with("-x86")),
        None => true,
    }
}

fn expand(list: &Value, vars: &HashMap<&str, String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in list.as_array().into_iter().flatten() {
        if let Some(arg) = item.as_str() {
            out.push(substitute(arg, vars));
        } else if rules_allow(&item["rules"]) {
            match &item["value"] {
                Value::String(s) => out.push(substitute(s, vars)),
                Value::Array(values) => out.extend(
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| substitute(s, vars)),
                ),
                _ => {}
            }
        }
    }
    out
}

fn substitute(template: &str, vars: &HashMap<&str, String>) -> String {
    vars.iter().fold(template.to_owned(), |text, (key, value)| {
        text.replace(&format!("${{{key}}}"), value)
    })
}

// ---------- files and downloads ----------

/// Joins a path taken from downloaded metadata, refusing anything that could escape `base`.
fn safe_join(base: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if relative.is_empty() || !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("Unsafe path in metadata: {relative:?}"));
    }
    Ok(base.join(path))
}

fn entry(info: &Value, path: PathBuf) -> Result<Download, String> {
    match (info["url"].as_str(), info["sha1"].as_str()) {
        (Some(url), Some(sha1)) => Ok(Download {
            url: url.into(),
            path,
            sha1: sha1.into(),
        }),
        _ => Err(format!("Missing download info for {}", path.display())),
    }
}

fn asset_hash(object: &Value) -> Result<&str, String> {
    object["hash"]
        .as_str()
        .filter(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| "Asset index contains a bad hash".into())
}

fn create_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(dir) => {
            fs::create_dir_all(dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))
        }
        None => Ok(()),
    }
}

fn file_sha1(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Skips files that already verify; otherwise downloads to a temp file, verifies, renames.
fn download(http: &Client, item: &Download) -> Result<(), String> {
    if file_sha1(&item.path).is_ok_and(|hash| hash == item.sha1) {
        return Ok(());
    }
    create_parent(&item.path)?;
    let mut temp = item.path.clone().into_os_string();
    temp.push(".part");
    let temp = PathBuf::from(temp);

    let attempt = || -> Result<(), String> {
        let mut response = http
            .get(&item.url)
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?;
        let mut file = File::create(&temp).map_err(|e| e.to_string())?;
        io::copy(&mut response, &mut file).map_err(|e| e.to_string())?;
        drop(file);
        if file_sha1(&temp).map_err(|e| e.to_string())? != item.sha1 {
            return Err("checksum mismatch".into());
        }
        fs::rename(&temp, &item.path).map_err(|e| e.to_string())
    };

    let mut last_error = String::new();
    for retry in 0..3 {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(e) => last_error = e,
        }
        thread::sleep(Duration::from_secs(retry + 1));
    }
    let _ = fs::remove_file(&temp);
    Err(format!("Failed to download {}: {last_error}", item.url))
}

fn download_all(
    http: &Client,
    mut items: Vec<Download>,
    label: &str,
    progress: &(dyn Fn(String, f32) + Sync),
) -> Result<(), String> {
    // Two libraries can name the same file; never let two workers write it at once.
    let mut paths = HashSet::new();
    items.retain(|item| paths.insert(item.path.clone()));

    let total = items.len();
    let queue = Mutex::new(items.into_iter());
    let done = AtomicUsize::new(0);
    let failure = Mutex::new(None);

    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                loop {
                    if failure.lock().unwrap().is_some() {
                        break;
                    }
                    let Some(item) = queue.lock().unwrap().next() else {
                        break;
                    };
                    if let Err(e) = download(http, &item) {
                        *failure.lock().unwrap() = Some(e);
                        break;
                    }
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress(format!("{label}  {n}/{total}"), n as f32 / total as f32);
                }
            });
        }
    });

    match failure.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn get_json(http: &Client, url: &str) -> Result<Value, String> {
    http.get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|e| format!("Request to {url} failed: {e}"))
}

fn read_json_file(path: &Path) -> Result<Value, String> {
    let file = File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    serde_json::from_reader(io::BufReader::new(file))
        .map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))
}

fn extract_natives(jar: &Path, target: &Path) -> Result<(), String> {
    let file = File::open(jar).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Bad native JAR: {e}"))?;
    for i in 0..archive.len() {
        let mut item = archive.by_index(i).map_err(|e| e.to_string())?;
        // Keep only the file name, so entries cannot escape the target folder.
        let Some(name) = item
            .enclosed_name()
            .and_then(|p| p.file_name().map(|n| n.to_owned()))
        else {
            continue;
        };
        let extension = Path::new(&name).extension().and_then(|e| e.to_str());
        if item.is_dir() || !matches!(extension, Some("dll" | "so")) {
            continue;
        }
        let path = target.join(name);
        // A running game locks its DLLs on Windows, so leave matching files alone.
        if fs::metadata(&path).is_ok_and(|m| m.len() == item.size()) {
            continue;
        }
        let mut out = File::create(&path).map_err(|e| e.to_string())?;
        io::copy(&mut item, &mut out).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---------- Java ----------

fn find_java(required: u32, custom: &str) -> Result<PathBuf, String> {
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    let custom = custom.trim();
    if !custom.is_empty() {
        let path = PathBuf::from(custom);
        return match java_major(&path) {
            Some(v) if v >= required => Ok(path),
            Some(v) => Err(format!(
                "This version needs Java {required}, but {custom} is Java {v}."
            )),
            None => Err(format!("{custom} is not a working Java executable.")),
        };
    }

    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("JAVA_HOME") {
        candidates.push(PathBuf::from(home).join("bin").join(exe));
    }
    candidates.push(PathBuf::from(exe)); // whatever is on PATH

    let roots: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files\Java",
            r"C:\Program Files\Eclipse Adoptium",
            r"C:\Program Files\Microsoft",
            r"C:\Program Files\Zulu",
        ]
    } else {
        &["/usr/lib/jvm", "/usr/lib64/jvm", "/opt/java"]
    };
    for root in roots {
        for dir in fs::read_dir(root).into_iter().flatten().flatten() {
            candidates.push(dir.path().join("bin").join(exe));
        }
    }

    candidates
        .into_iter()
        .filter_map(|path| java_major(&path).map(|v| (v, path)))
        // Old Minecraft (Java 8) breaks on newer runtimes, so require an exact match there.
        .filter(|(v, _)| {
            if required == 8 {
                *v == 8
            } else {
                *v >= required
            }
        })
        .min_by_key(|(v, _)| *v)
        .map(|(_, path)| path)
        .ok_or_else(|| {
            format!("Java {required} (64-bit) not found. Install it, or set its path in Settings.")
        })
}

fn java_major(path: &Path) -> Option<u32> {
    let mut command = Command::new(path);
    command.arg("-version");
    hide_console(&mut command);
    let output = command.output().ok()?;
    parse_java_major(&String::from_utf8_lossy(&output.stderr))
}

fn parse_java_major(output: &str) -> Option<u32> {
    let version = output.split("version \"").nth(1)?.split('"').next()?;
    let mut parts = version.split(['.', '_', '-', '+']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = command;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rules_filter_by_os_arch_and_feature() {
        assert!(rules_allow(&Value::Null));
        assert!(rules_allow(
            &json!([{"action": "allow", "os": {"name": OS_NAME}}])
        ));
        assert!(!rules_allow(
            &json!([{"action": "allow", "os": {"name": "osx"}}])
        ));
        assert!(!rules_allow(
            &json!([{"action": "allow", "os": {"arch": "x86"}}])
        ));
        assert!(!rules_allow(
            &json!([{"action": "allow", "features": {"is_demo_user": true}}])
        ));
        assert!(!arch_allowed("org.lwjgl:lwjgl:3.3.3:natives-windows-arm64"));
        assert!(!arch_allowed("org.lwjgl:lwjgl:3.3.3:natives-windows-x86"));
        assert!(arch_allowed(
            "io.netty:netty-transport-native-epoll:4.1:linux-x86_64"
        ));
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        let base = Path::new("base");
        assert!(safe_join(base, "a/b.jar").is_ok());
        assert!(safe_join(base, "../b.jar").is_err());
        assert!(safe_join(base, "/etc/passwd").is_err());
    }

    #[test]
    fn java_versions_parse() {
        assert_eq!(
            parse_java_major("openjdk version \"25.0.1\" 2025-10-21"),
            Some(25)
        );
        assert_eq!(parse_java_major("java version \"1.8.0_441\""), Some(8));
    }
}
