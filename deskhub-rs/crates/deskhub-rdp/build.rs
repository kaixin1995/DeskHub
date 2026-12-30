use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_freerdp3)");
    println!("cargo:rerun-if-changed=csrc/freerdp_bridge.h");
    println!("cargo:rerun-if-changed=csrc/freerdp_bridge.c");
    println!("cargo:rerun-if-changed=csrc/win_cliprdr.h");
    println!("cargo:rerun-if-changed=csrc/win_cliprdr.c");
    println!("cargo:rerun-if-env-changed=VCPKG_ROOT");
    println!("cargo:rerun-if-env-changed=DESKHUB_FREERDP_PREFIX");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(&manifest_dir);
    println!(
        "cargo:rerun-if-changed={}",
        workspace_root
            .join("vcpkg_installed")
            .join("x64-windows-static")
            .join("include")
            .display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        workspace_root
            .join("vcpkg_installed")
            .join("x64-windows")
            .join("include")
            .display()
    );

    let mut candidates = Vec::new();
    if let Ok(explicit) = env::var("DESKHUB_FREERDP_PREFIX") {
        candidates.push(PathBuf::from(explicit));
    }
    // 优先使用 x64-windows-static 全静态库，实现零外部 DLL 单 exe 发布；未安装时自动回退动态库
    candidates.push(workspace_root.join("vcpkg_installed").join("x64-windows-static"));
    candidates.push(workspace_root.join("vcpkg_installed").join("x64-windows"));
    if let Ok(vcpkg_root) = env::var("VCPKG_ROOT") {
        candidates.push(PathBuf::from(&vcpkg_root).join("installed").join("x64-windows-static"));
        candidates.push(PathBuf::from(&vcpkg_root).join("installed").join("x64-windows"));
    }

    let found_prefix = candidates.into_iter().find(|prefix| {
        prefix.join("include").join("freerdp").join("freerdp.h").exists()
            || prefix
                .join("include")
                .join("freerdp3")
                .join("freerdp")
                .join("freerdp.h")
                .exists()
    });

    let Some(prefix) = found_prefix else {
        println!(
            "cargo:warning=FreeRDP 3 headers not found yet (run `vcpkg install --triplet x64-windows-static` in deskhub-rs). Building stub fallback."
        );
        return;
    };

    let inc_root = prefix.join("include");
    let inc_freerdp3 = inc_root.join("freerdp3");
    let inc_winpr3 = inc_root.join("winpr3");
    let lib_dir = prefix.join("lib");
    let freerdp_sub_lib_dir = lib_dir.join("freerdp3");
    let is_static = lib_dir.join("libcrypto.lib").exists() && !prefix.join("bin").join("freerdp3.dll").exists();

    let mut build = cc::Build::new();
    build.file("csrc/freerdp_bridge.c");
    if env::var("CARGO_CFG_WINDOWS").is_ok() {
        build.file("csrc/win_cliprdr.c");
    }
    build.include("csrc");
    build.include(&inc_root);
    if inc_freerdp3.exists() {
        build.include(&inc_freerdp3);
    }
    if inc_winpr3.exists() {
        build.include(&inc_winpr3);
    }
    build.define("UNICODE", None);
    build.define("_UNICODE", None);
    build.flag_if_supported("/utf-8");
    if is_static {
        build.static_crt(true);
    }
    build.warnings(false);
    build.compile("deskhub_freerdp_bridge");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    if freerdp_sub_lib_dir.exists() {
        println!("cargo:rustc-link-search=native={}", freerdp_sub_lib_dir.display());
    }

    if is_static {
        // 全静态链接 FreeRDP 3 + WinPR 3 + OpenSSL 3（内置 legacy MD4/RC4）+ zlib + cJSON
        // 兼容不同 vcpkg 版本的静态 zlib 产物命名（zlib 1.4+ 为 libzs.lib，早期版本为 zlib.lib / zlibstatic.lib）
        let zlib_name = ["libzs", "zlib", "zlibstatic"]
            .into_iter()
            .find(|name| lib_dir.join(format!("{name}.lib")).exists())
            .unwrap_or("zlib");

        for lib in [
            "freerdp-client3",
            "rdpsnd-common",
            "remdesk-common",
            "freerdp3",
            "winpr3",
            "libssl",
            "libcrypto",
            zlib_name,
            "cjson",
        ] {
            if lib_dir.join(format!("{lib}.lib")).exists()
                || freerdp_sub_lib_dir.join(format!("{lib}.lib")).exists()
            {
                println!("cargo:rustc-link-lib=static:-bundle={lib}");
            }
        }
        if env::var("CARGO_CFG_WINDOWS").is_ok() {
            for sys in [
                "ws2_32",
                "crypt32",
                "credui",
                "cfgmgr32",
                "winmm",
                "shlwapi",
                "pathcch",
                "ncrypt",
                "dbghelp",
                "secur32",
                "advapi32",
                "rpcrt4",
                "ntdsapi",
                "user32",
                "gdi32",
                "shell32",
                "ole32",
                "oleaut32",
                "uuid",
                "winspool",
                "bcrypt",
                "iphlpapi",
                "imm32",
                "version",
                "setupapi",
                "netapi32",
            ] {
                println!("cargo:rustc-link-lib=dylib={sys}");
            }
        }
        println!("cargo:rustc-env=DESKHUB_FREERDP_BIN_DIR=");
    } else {
        println!("cargo:rustc-link-lib=dylib=freerdp3");
        println!("cargo:rustc-link-lib=dylib=freerdp-client3");
        println!("cargo:rustc-link-lib=dylib=winpr3");
        if env::var("CARGO_CFG_WINDOWS").is_ok() {
            for sys in ["ws2_32", "user32", "shell32", "ole32", "oleaut32", "uuid"] {
                println!("cargo:rustc-link-lib=dylib={sys}");
            }
        }
        let bin_dir = prefix.join("bin");
        println!("cargo:rustc-env=DESKHUB_FREERDP_BIN_DIR={}", bin_dir.display());
    }
    println!("cargo:rustc-cfg=has_freerdp3");
}
