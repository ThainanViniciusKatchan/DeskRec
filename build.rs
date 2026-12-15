use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    slint_build::compile("ui/app.slint").expect("falha ao compilar ui/app.slint");

    println!("cargo:rerun-if-changed=ui/icons/DeskRec.ico");
    println!("cargo:rerun-if-changed=ui/icons/DeskRec.svg");
    println!("cargo:rerun-if-changed=models/selfie_segmenter_square.onnx");
    println!("cargo:rerun-if-changed=models/selfie_segmenter_landscape.onnx");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && let Err(err) = embed_windows_icon()
    {
        panic!("falha ao embutir ícone Windows: {err}");
    }
}

/// Compila o recurso Win32 com `ui/icons/DeskRec.ico` e vincula ao binário `deskrec`.
fn embed_windows_icon() -> Result<(), String> {
    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR ausente")?);
    let icon_path = manifest_dir.join("ui").join("icons").join("DeskRec.ico");
    if !icon_path.is_file() {
        return Err(format!("ícone não encontrado: {}", icon_path.display()));
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!(
            "cargo:warning=rc.exe não encontrado; ícone do executável Windows não foi embutido"
        );
        return Ok(());
    };

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").ok_or("OUT_DIR ausente")?);
    let rc_path = out_dir.join("deskrec.rc");
    let res_path = out_dir.join("deskrec.res");

    let icon_escaped = icon_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 ICON \"{icon_escaped}\"\n");
    fs::write(&rc_path, rc_content)
        .map_err(|err| format!("não foi possível escrever {}: {err}", rc_path.display()))?;

    let output = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .map_err(|err| format!("falha ao executar {}: {err}", rc_exe.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "{} retornou {}: {}{}",
            rc_exe.display(),
            output.status,
            stdout.trim(),
            stderr.trim()
        ));
    }

    println!("cargo:rustc-link-arg-bin=deskrec={}", res_path.display());
    Ok(())
}

/// Localiza o compilador de recursos `rc.exe` do Windows SDK.
fn find_rc_exe() -> Option<PathBuf> {
    let arch = rc_arch();

    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(sdk_bin) = env::var_os("WindowsSdkVerBinPath").map(PathBuf::from) {
        for candidate in [
            arch.map(|a| sdk_bin.join(a).join("rc.exe")),
            Some(sdk_bin.join("rc.exe")),
        ]
        .into_iter()
        .flatten()
        {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let arch = arch?;
    for root_var in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Some(root) = env::var_os(root_var) else {
            continue;
        };
        let kits_bin = Path::new(&root).join("Windows Kits").join("10").join("bin");
        if let Some(found) = find_rc_in_kits_bin(&kits_bin, arch) {
            return Some(found);
        }
    }

    None
}

fn find_rc_in_kits_bin(kits_bin: &Path, arch: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let parsed = parse_sdk_version(&name)?;
            Some((parsed, path))
        })
        .collect();

    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions
        .into_iter()
        .map(|(_, dir)| dir.join(arch).join("rc.exe"))
        .find(|candidate| candidate.is_file())
}

fn parse_sdk_version(name: &str) -> Option<Vec<u32>> {
    let parts: Vec<u32> = name
        .split('.')
        .map(|part| part.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() { None } else { Some(parts) }
}

fn rc_arch() -> Option<&'static str> {
    match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => Some("x64"),
        Ok("x86") => Some("x86"),
        Ok("aarch64") => Some("arm64"),
        _ => None,
    }
}
