use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use tokio::process::Command;
use tracing::debug;
use uv_cache::Cache;
use uv_cli::PepipInstallArgs;
use uv_fs::Simplified;
use uv_static::EnvVars;

use crate::child;
use crate::commands::ExitStatus;
use crate::printer::Printer;

#[derive(Debug)]
struct StoredDistribution {
    name: String,
    entries: BTreeSet<OsString>,
    store_path: PathBuf,
}

pub(crate) async fn pepip_passthrough(args: Vec<OsString>, cache: &Cache) -> Result<ExitStatus> {
    run_uv(args, cache).await
}

pub(crate) async fn pepip_install(
    args: PepipInstallArgs,
    cache: &Cache,
    printer: Printer,
) -> Result<ExitStatus> {
    let pepip_home = pepip_home()?;
    let global_venv = pepip_home.join("global-venv");

    let status = ensure_global_venv(&global_venv, cache).await?;
    if !status_success(status) {
        return Ok(status);
    }

    let mut target_python = python_in_venv(&args.venv);
    if !target_python.exists() {
        target_python = python_in_venv(&global_venv);
    }

    fs_err::create_dir_all(&pepip_home)?;
    let staging_dir = tempfile::Builder::new()
        .prefix(".staging.")
        .tempdir_in(&pepip_home)
        .with_context(|| {
            format!(
                "Failed to create staging directory in `{}`",
                pepip_home.user_display()
            )
        })?;
    let staging_site = staging_dir.path().join("site-packages");

    let status = install_into_staging(&args, &target_python, &staging_site, cache).await?;
    if !status_success(status) {
        return Ok(status);
    }

    let distributions = store_resolved_distributions(&staging_site, &target_python, &pepip_home)?;

    let status = ensure_local_venv(&args.venv, cache).await?;
    if !status_success(status) {
        return Ok(status);
    }

    let local_site = site_packages(&args.venv)?;
    let mut linked_entries = BTreeSet::new();
    let dist_names = distributions
        .iter()
        .map(|distribution| distribution.name.clone())
        .collect::<BTreeSet<_>>();

    for distribution in &distributions {
        linked_entries.extend(distribution.entries.iter().cloned());
    }

    remove_stale_distribution_links(&local_site, &dist_names, &linked_entries)?;
    for distribution in &distributions {
        link_packages(&distribution.store_path, &local_site, &distribution.entries)?;
    }

    let entry_count = linked_entries.len();
    let entry_word = if entry_count == 1 { "entry" } else { "entries" };
    writeln!(
        printer.stdout(),
        "Successfully installed and linked {entry_count} {entry_word} into '{}'.",
        args.venv.user_display()
    )?;

    Ok(ExitStatus::Success)
}

fn status_success(status: ExitStatus) -> bool {
    matches!(status, ExitStatus::Success | ExitStatus::External(0))
}

async fn ensure_global_venv(global_venv: &Path, cache: &Cache) -> Result<ExitStatus> {
    if global_venv.exists() {
        return Ok(ExitStatus::Success);
    }

    if let Some(parent) = global_venv.parent() {
        fs_err::create_dir_all(parent)?;
    }

    run_uv(
        [OsString::from("venv"), global_venv.as_os_str().to_os_string()],
        cache,
    )
    .await
}

async fn ensure_local_venv(local_venv: &Path, cache: &Cache) -> Result<ExitStatus> {
    if local_venv.exists() {
        return Ok(ExitStatus::Success);
    }

    run_uv(
        [OsString::from("venv"), local_venv.as_os_str().to_os_string()],
        cache,
    )
    .await
}

async fn install_into_staging(
    args: &PepipInstallArgs,
    target_python: &Path,
    staging_site: &Path,
    cache: &Cache,
) -> Result<ExitStatus> {
    let mut command_args = vec![
        OsString::from("pip"),
        OsString::from("install"),
        OsString::from("--python"),
        target_python.as_os_str().to_os_string(),
        OsString::from("--target"),
        staging_site.as_os_str().to_os_string(),
    ];

    command_args.extend(
        args.package
            .iter()
            .map(|package| OsString::from(package.as_str())),
    );
    if let Some(requirements) = &args.requirements {
        command_args.push(OsString::from("-r"));
        command_args.push(requirements.as_os_str().to_os_string());
    }

    run_uv(command_args, cache).await
}

async fn run_uv(args: impl IntoIterator<Item = OsString>, cache: &Cache) -> Result<ExitStatus> {
    let current_exe =
        std::env::current_exe().context("Failed to locate the current uv executable")?;
    debug!("Running `{}` with pepip arguments", current_exe.user_display());

    let mut command = Command::new(current_exe);
    command
        .args(args)
        .env(EnvVars::UV_CACHE_DIR, cache.root())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let child = command.spawn().context("Failed to spawn uv subprocess")?;
    child::run_to_completion(child).await
}

fn pepip_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("PEPIP_HOME") {
        return Ok(PathBuf::from(home));
    }

    let home = etcetera::home_dir().context("Failed to determine home directory")?;
    Ok(home.join(".pepip"))
}

fn python_in_venv(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

fn site_packages(venv: &Path) -> Result<PathBuf> {
    let python = python_in_venv(venv);
    if python.exists() {
        let output = std::process::Command::new(&python)
            .arg("-c")
            .arg("import sysconfig; print(sysconfig.get_path('purelib'))")
            .output()
            .with_context(|| {
                format!(
                    "Failed to query site-packages via `{}`",
                    python.user_display()
                )
            })?;
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let path = stdout.trim();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    if cfg!(windows) {
        return Ok(venv.join("Lib").join("site-packages"));
    }

    let lib = venv.join("lib");
    if lib.exists() {
        for entry in fs_err::read_dir(&lib)? {
            let entry = entry?;
            let file_name = entry.file_name();
            if file_name.to_string_lossy().starts_with("python") {
                return Ok(entry.path().join("site-packages"));
            }
        }
    }

    bail!(
        "Could not determine site-packages for `{}` because its Python interpreter was not found",
        venv.user_display()
    )
}

fn store_resolved_distributions(
    staging_site: &Path,
    target_python: &Path,
    pepip_home: &Path,
) -> Result<Vec<StoredDistribution>> {
    let store_root = package_store_root(target_python, pepip_home)?;
    let mut distributions = Vec::new();

    for entry in fs_err::read_dir(staging_site)? {
        let entry = entry?;
        let path = entry.path();
        if path
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .is_some_and(|file_name| file_name.ends_with(".dist-info"))
        {
            distributions.push(store_distribution(staging_site, &path, &store_root)?);
        }
    }

    if distributions.is_empty() {
        bail!(
            "No distributions were installed into `{}`",
            staging_site.user_display()
        );
    }

    Ok(distributions)
}

fn store_distribution(
    staging_site: &Path,
    dist_info: &Path,
    store_root: &Path,
) -> Result<StoredDistribution> {
    let (name, version) = metadata_from_dist_info(dist_info)?;
    let entries = record_roots(dist_info, staging_site)?;
    let store_path = store_root.join(safe_store_name(&name, &version));

    if !store_path.exists() {
        fs_err::create_dir_all(store_path.parent().ok_or_else(|| {
            anyhow!(
                "Store path `{}` does not have a parent directory",
                store_path.user_display()
            )
        })?)?;
        let temporary = tempfile::Builder::new()
            .prefix(&format!(".{}.", safe_store_name(&name, &version)))
            .tempdir_in(store_path.parent().ok_or_else(|| {
                anyhow!(
                    "Store path `{}` does not have a parent directory",
                    store_path.user_display()
                )
            })?)?;
        let candidate = temporary.path().join("package");
        copy_entries(staging_site, &candidate, &entries)?;
        match fs_err::rename(&candidate, &store_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }

    Ok(StoredDistribution {
        name,
        entries,
        store_path,
    })
}

fn package_store_root(target_python: &Path, pepip_home: &Path) -> Result<PathBuf> {
    let output = std::process::Command::new(target_python)
        .arg("-c")
        .arg(concat!(
            "import platform, sys; ",
            "print(f'{sys.implementation.cache_tag}-",
            "{sys.platform}-{platform.machine() or \"unknown\"}')",
        ))
        .output();

    let scope = match output {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let scope = stdout.trim();
            if scope.is_empty() {
                "unknown".to_string()
            } else {
                scope.to_string()
            }
        }
        Ok(_) | Err(_) => "unknown".to_string(),
    };

    Ok(pepip_home.join("packages").join(safe_scope(&scope)))
}

fn metadata_from_dist_info(dist_info: &Path) -> Result<(String, String)> {
    let metadata = dist_info.join("METADATA");
    if metadata.exists() {
        let metadata = fs_err::read_to_string(&metadata)?;
        let name = metadata_header(&metadata, "Name");
        let version = metadata_header(&metadata, "Version");
        if let (Some(name), Some(version)) = (name, version) {
            return Ok((name, version));
        }
    }

    let file_name = dist_info
        .file_name()
        .and_then(|file_name| file_name.to_str())
        .ok_or_else(|| anyhow!("Invalid dist-info path `{}`", dist_info.user_display()))?;
    let stem = file_name
        .strip_suffix(".dist-info")
        .ok_or_else(|| anyhow!("Invalid dist-info directory `{file_name}`"))?;
    let Some((name, version)) = stem.rsplit_once('-') else {
        bail!("Could not determine package metadata for `{file_name}`");
    };
    Ok((name.to_string(), version.to_string()))
}

fn metadata_header(metadata: &str, header: &str) -> Option<String> {
    let prefix = format!("{header}:");
    metadata.lines().find_map(|line| {
        line.strip_prefix(&prefix)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn record_roots(dist_info: &Path, site_packages: &Path) -> Result<BTreeSet<OsString>> {
    let mut entries = BTreeSet::new();
    if let Some(file_name) = dist_info.file_name() {
        entries.insert(file_name.to_os_string());
    }

    let top_level = dist_info.join("top_level.txt");
    if top_level.exists() {
        for line in fs_err::read_to_string(&top_level)?.lines() {
            let name = line.trim();
            if name.is_empty() {
                continue;
            }
            for candidate in [OsString::from(name), OsString::from(format!("{name}.py"))] {
                if site_packages.join(&candidate).exists() {
                    entries.insert(candidate);
                }
            }
        }
    }

    let record = dist_info.join("RECORD");
    if !record.exists() {
        return Ok(entries);
    }

    for line in fs_err::read_to_string(record)?.lines() {
        let Some(path) = record_path(line) else {
            continue;
        };
        let path = Path::new(path);
        if path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            continue;
        }
        let Some(root) = path.components().next().and_then(|component| match component {
            Component::Normal(root) => Some(root.to_os_string()),
            _ => None,
        }) else {
            continue;
        };
        if root == OsString::from("bin")
            || root == OsString::from("__pycache__")
            || root.to_string_lossy().ends_with(".data")
        {
            continue;
        }
        if site_packages.join(&root).exists() {
            entries.insert(root);
        }
    }

    Ok(entries)
}

fn record_path(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix('"') {
        let mut previous_quote = false;
        for (index, character) in rest.char_indices() {
            if character != '"' {
                previous_quote = false;
                continue;
            }
            if previous_quote {
                previous_quote = false;
                continue;
            }
            let remainder = &rest[index + character.len_utf8()..];
            if remainder.starts_with(',') {
                return Some(&rest[..index]);
            }
            previous_quote = true;
        }
        None
    } else {
        line.split(',').next()
    }
}

fn copy_entries(
    source_site: &Path,
    destination_site: &Path,
    entries: &BTreeSet<OsString>,
) -> Result<()> {
    fs_err::create_dir_all(destination_site)?;
    for name in entries {
        let source = source_site.join(name);
        let destination = destination_site.join(name);
        if !source.exists() || destination.exists() {
            continue;
        }
        copy_entry(&source, &destination)?;
    }
    Ok(())
}

fn copy_entry(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs_err::symlink_metadata(source)?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        let target = fs_err::read_link(source)?;
        create_symlink(&target, destination, source.is_dir())?;
    } else if file_type.is_dir() {
        fs_err::create_dir_all(destination)?;
        for entry in fs_err::read_dir(source)? {
            let entry = entry?;
            copy_entry(&entry.path(), &destination.join(entry.file_name()))?;
        }
    } else {
        fs_err::copy(source, destination)?;
    }
    Ok(())
}

fn remove_stale_distribution_links(
    local_site: &Path,
    dist_names: &BTreeSet<String>,
    keep_entries: &BTreeSet<OsString>,
) -> Result<()> {
    if !local_site.exists() {
        return Ok(());
    }

    let normalized_names = dist_names
        .iter()
        .map(|name| normalize_dist_name(name))
        .collect::<BTreeSet<_>>();

    for entry in fs_err::read_dir(local_site)? {
        let entry = entry?;
        let path = entry.path();
        if keep_entries.contains(&entry.file_name())
            || !fs_err::symlink_metadata(&path)?.file_type().is_symlink()
        {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|file_name| file_name.to_str()) else {
            continue;
        };
        if !(file_name.ends_with(".dist-info") || file_name.ends_with(".egg-info")) {
            continue;
        }
        if let Some(dist_name) = dist_name_from_info_entry(&path)?
            && normalized_names.contains(&normalize_dist_name(&dist_name))
        {
            fs_err::remove_file(path)?;
        }
    }

    Ok(())
}

fn link_packages(
    global_site: &Path,
    local_site: &Path,
    entries: &BTreeSet<OsString>,
) -> Result<()> {
    fs_err::create_dir_all(local_site).with_context(|| {
        format!(
            "Failed to prepare local site-packages at `{}`",
            local_site.user_display()
        )
    })?;

    for name in entries {
        let global_entry = global_site.join(name);
        let local_entry = local_site.join(name);

        if !global_entry.exists() {
            continue;
        }

        if fs_err::symlink_metadata(&local_entry)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            if fs_err::canonicalize(&local_entry).ok() == fs_err::canonicalize(&global_entry).ok() {
                continue;
            }
            fs_err::remove_file(&local_entry).with_context(|| {
                format!(
                    "Failed to replace existing symlink at `{}`",
                    local_entry.user_display()
                )
            })?;
        } else if local_entry.exists() {
            continue;
        }

        create_symlink(&global_entry, &local_entry, global_entry.is_dir()).with_context(|| {
            format!(
                "Failed to create symlink from `{}` to `{}`",
                local_entry.user_display(),
                global_entry.user_display()
            )
        })?;
    }

    Ok(())
}

fn create_symlink(target: &Path, link: &Path, target_is_directory: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        let _ = target_is_directory;
        fs_err::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    {
        if target_is_directory {
            fs_err::os::windows::fs::symlink_dir(target, link)
        } else {
            fs_err::os::windows::fs::symlink_file(target, link)
        }
    }
}

fn dist_name_from_info_entry(entry: &Path) -> Result<Option<String>> {
    let metadata = entry.join("METADATA");
    if metadata.exists() {
        let metadata = fs_err::read_to_string(metadata)?;
        if let Some(name) = metadata_header(&metadata, "Name") {
            return Ok(Some(name));
        }
    }

    let Some(file_name) = entry.file_name().and_then(|file_name| file_name.to_str()) else {
        return Ok(None);
    };

    for suffix in [".dist-info", ".egg-info"] {
        if let Some(stem) = file_name.strip_suffix(suffix) {
            if let Some((name, _version)) = stem.rsplit_once('-') {
                return Ok(Some(name.to_string()));
            }
            return Ok(Some(stem.to_string()));
        }
    }

    Ok(None)
}

fn safe_store_name(name: &str, version: &str) -> String {
    format!(
        "{}-{}",
        normalize_dist_name(name),
        version
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric()
                    || matches!(character, '.' | '_' | '!' | '+' | '-')
                {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>()
    )
}

fn safe_scope(scope: &str) -> String {
    scope
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn normalize_dist_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut previous_separator = false;
    for character in name.chars() {
        if matches!(character, '-' | '_' | '.') {
            if !previous_separator {
                normalized.push('-');
                previous_separator = true;
            }
        } else {
            normalized.extend(character.to_lowercase());
            previous_separator = false;
        }
    }
    normalized
}
