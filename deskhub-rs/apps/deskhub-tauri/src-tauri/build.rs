use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn emit_rerun_recursive(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                emit_rerun_recursive(&p);
            } else {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
    }
}

fn main() {
    // 前端编译产物与配置变更时递归触发嵌入（防止 Windows 目录 mtime 未变导致增量编译打包旧版 web/dist）
    let dist_dir = Path::new("../web/dist");
    emit_rerun_recursive(dist_dir);
    generate_embedded_web_assets(dist_dir);
    println!("cargo:rerun-if-changed=tauri.conf.json");
    println!("cargo:rerun-if-changed=capabilities");
    println!("cargo:rerun-if-env-changed=DESKHUB_FREERDP_PREFIX");
    println!("cargo:rerun-if-env-changed=VCPKG_ROOT");
    tauri_build::build();
    copy_vcpkg_runtime_dlls();
}

/// 将 `../web/dist` 全部前端静态产物在构建期以 Gzip 最高压缩嵌入单文件二进制，供内嵌 Web 工作台零外部文件直出。
fn generate_embedded_web_assets(dist_dir: &Path) {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let gz_dir = out_dir.join("web_assets_gz");
    let _ = fs::create_dir_all(&gz_dir);

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files_recursive(dist_dir, dist_dir, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut code = String::from(
        "pub const EMBEDDED_WEB_ASSETS: &[deskhub_web::EmbeddedAsset] = &[\n",
    );
    for (idx, (url_path, abs_path)) in files.iter().enumerate() {
        let Ok(raw) = fs::read(abs_path) else {
            continue;
        };
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(&raw).is_err() {
            continue;
        }
        let Ok(gz_bytes) = enc.finish() else {
            continue;
        };
        let gz_name = format!("asset_{idx}.gz");
        let gz_path = gz_dir.join(&gz_name);
        if fs::write(&gz_path, &gz_bytes).is_err() {
            continue;
        }
        let mime = guess_mime(url_path);
        code.push_str(&format!(
            "    deskhub_web::EmbeddedAsset {{\n        path: {url_path:?},\n        content_type: {mime:?},\n        gzip_bytes: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/web_assets_gz/{gz_name}\")),\n    }},\n"
        ));
    }
    code.push_str("];\n");

    let rs_path = out_dir.join("embedded_web_assets.rs");
    fs::write(&rs_path, code).expect("failed to write embedded_web_assets.rs");
}

fn collect_files_recursive(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_files_recursive(root, &path, out);
            } else if path.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                let rel_str = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((format!("/{rel_str}"), path));
            }
        }
    }
}

fn guess_mime(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".wasm") {
        "application/wasm"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else if lower.ends_with(".woff") {
        "font/woff"
    } else if lower.ends_with(".ttf") {
        "font/ttf"
    } else if lower.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// 将 vcpkg 构建出的 FreeRDP 3 及其依赖 DLL 自动复制到 target/<profile>/ 目录，确保双击/cargo run 零依赖报错。
fn copy_vcpkg_runtime_dlls() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap_or(&manifest_dir);

    // 兼容所有 Cargo 版本的 OUT_DIR 层级：向上找到 `build` 目录，其父目录即为 `target/<profile>`
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target_profile_dir = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .map(PathBuf::from);

    let Some(target_profile_dir) = target_profile_dir else {
        return;
    };

    let mut candidates = Vec::new();
    if let Ok(prefix) = env::var("DESKHUB_FREERDP_PREFIX") {
        candidates.push(PathBuf::from(prefix).join("bin"));
    }
    candidates.push(workspace_root.join("vcpkg_installed").join("x64-windows").join("bin"));
    if let Ok(vcpkg_root) = env::var("VCPKG_ROOT") {
        candidates.push(PathBuf::from(vcpkg_root).join("installed").join("x64-windows").join("bin"));
    }

    if let Some(bin_dir) = candidates.into_iter().find(|d| d.is_dir()) {
        println!("cargo:rerun-if-changed={}", bin_dir.display());
        if let Ok(entries) = fs::read_dir(&bin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
                    && let Some(name) = path.file_name()
                {
                    let dst = target_profile_dir.join(name);
                    let _ = fs::copy(&path, &dst);
                }
            }
        }
    }

    // 独立随包复制 vcruntime140.dll / vcruntime140_1.dll（总计 ~150KB），确保未安装 VC++ Redistributable 的干净 Windows 也能零报错启动 FreeRDP 3
    let sys_root = env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let sys32 = PathBuf::from(sys_root).join("System32");
    for dll_name in ["vcruntime140.dll", "vcruntime140_1.dll"] {
        let sys_dll = sys32.join(dll_name);
        if sys_dll.is_file() {
            let _ = fs::copy(&sys_dll, target_profile_dir.join(dll_name));
        }
    }
}
