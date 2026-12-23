//! build.rs
//!
//! gnullvm 타겟의 web-wreq 빌드는 BoringSSL 때문에 C++ 런타임을 쓴다. btls-sys 가 넘기는 -lc++ 는
//! libc++.dll(그 안에서 libunwind.dll)과 libwinpthread-1.dll 을 import 해 llvm-mingw bin 이 PATH 에
//! 없는 곳에서는 exe 가 시작하지 못한다. 정적 라이브러리를 먼저 링크해 exe 하나로 실행되게 한다.
//!
//! Windows 타겟은 VERSIONINFO와 asInvoker manifest 리소스를 exe에 넣는다. 메타데이터 없는
//! 서명 없는 exe는 백신 ML 휴리스틱(Gen:Variant.* 범용 탐지)의 감점 요인이라 빌드 산출물
//! 첫 스캔 시점부터 제품 정보를 갖게 한다. 앱 아이콘(assets/icon/rust-fs-mcp.ico)도 같은 rc에
//! 넣어 링크 시점에 삽입한다. windres를 못 찾으면 경고만 남기고 계속 빌드한다.
//!

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const ICON_PATH: &str = "assets/icon/rust-fs-mcp.ico";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed={ICON_PATH}");
    println!("cargo:rerun-if-env-changed=RUSTC_LINKER");

    let target = env::var("TARGET").unwrap_or_default();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources();
    }
    // 의존성의 -lc++ 보다 앞에 놓여야 정적 심볼이 먼저 선택됨
    if target.contains("gnullvm") && env::var_os("CARGO_FEATURE_WEB_WREQ").is_some() {
        for library in ["c++", "unwind", "winpthread"] {
            println!("cargo:rustc-link-lib=static:-bundle={library}");
        }
    }
}

// 1. VERSIONINFO + manifest 리소스 삽입 ---------------------------------------
fn embed_windows_resources() {
    let Some(out_dir) = env::var_os("OUT_DIR").map(PathBuf::from) else {
        println!("cargo:warning=OUT_DIR is not set; the exe gets no icon or version info");
        return;
    };
    let name = env::var("CARGO_PKG_NAME").unwrap_or_default();
    let description = env::var("CARGO_PKG_DESCRIPTION")
        .unwrap_or_default()
        .replace('"', "\"\"");
    let license = env::var("CARGO_PKG_LICENSE").unwrap_or_default();
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let numeric_version = ["MAJOR", "MINOR", "PATCH"]
        .map(|part| env::var(format!("CARGO_PKG_VERSION_{part}")).unwrap_or_else(|_| "0".into()))
        .join(",");
    let dotted_version = numeric_version.replace(',', ".");

    // 1. manifest 작성
    let manifest_path = out_dir.join("app.manifest");
    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="{name}" version="{dotted_version}.0" processorArchitecture="*"/>
  <description>{description}</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
</assembly>
"#
    );

    // 2. rc 스크립트 작성
    // 아이콘은 CARGO_MANIFEST_DIR 기준 절대경로(슬래시)로 참조한다. 파일이 없으면 경고만 남기고 생략.
    let manifest_ref = manifest_path.display().to_string().replace('\\', "/");
    let icon_path = env::var_os("CARGO_MANIFEST_DIR")
        .map(|dir| PathBuf::from(dir).join(ICON_PATH))
        .filter(|path| path.is_file());
    let icon_line = match icon_path {
        Some(path) => format!(
            "1 ICON \"{}\"\n",
            path.display().to_string().replace('\\', "/")
        ),
        None => {
            println!("cargo:warning={ICON_PATH} is missing; the exe gets no icon");
            String::new()
        }
    };
    let rc_path = out_dir.join("app.rc");
    let rc_script = format!(
        r#"#pragma code_page(65001)
{icon_line}1 24 "{manifest_ref}"
1 VERSIONINFO
FILEVERSION {numeric_version},0
PRODUCTVERSION {numeric_version},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "{name} contributors"
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "{name}"
      VALUE "LegalCopyright", "Licensed under {license}"
      VALUE "OriginalFilename", "{name}.exe"
      VALUE "ProductName", "{name}"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    if let Err(e) =
        std::fs::write(&manifest_path, manifest).and_then(|()| std::fs::write(&rc_path, rc_script))
    {
        println!(
            "cargo:warning=cannot write the resource script ({e}); the exe gets no icon or version info"
        );
        return;
    }

    // 3. windres 후보 (링커 폴더 우선)
    // llvm-windres와 접두사 없는 windres는 호스트(x64) COFF를 기본 출력하므로
    // 크로스 타겟(aarch64 등)에서는 --target 트리플로 머신 타입을 지정해야 한다.
    let (mingw_arch, coff_machine): (String, u16) =
        match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("x86") => ("i686".to_string(), 0x014c),
            Ok("arm") => ("armv7".to_string(), 0x01c4),
            Ok("aarch64") => ("aarch64".to_string(), 0xaa64),
            Ok(arch) => (arch.to_string(), 0x8664),
            Err(_) => ("x86_64".to_string(), 0x8664),
        };
    let llvm_target = format!("--target={mingw_arch}-w64-mingw32");
    let tool_names = [
        (format!("{mingw_arch}-w64-mingw32-windres"), None),
        ("llvm-windres".to_string(), Some(llvm_target.as_str())),
        ("windres".to_string(), None),
    ];
    let linker_dir = env::var_os("RUSTC_LINKER")
        .map(PathBuf::from)
        .and_then(|linker| linker.parent().map(Path::to_path_buf));
    let mut candidates: Vec<(PathBuf, Option<&str>)> = Vec::new();
    if let Some(dir) = &linker_dir {
        for (tool, target_arg) in &tool_names {
            let exe_path = dir.join(format!("{tool}.exe"));
            if exe_path.is_file() {
                candidates.push((exe_path, *target_arg));
            }
        }
    }
    candidates.extend(
        tool_names
            .iter()
            .map(|(tool, target_arg)| (PathBuf::from(tool), *target_arg)),
    );

    // 4. 리소스 컴파일 및 링크
    // COFF 헤더 첫 2바이트(머신 타입, LE)가 타겟과 다르면 링커가 LNK1112로 죽으므로 버리고 다음 후보로 넘어간다.
    let object_path = out_dir.join("app-resource.o");
    for (windres, target_arg) in &candidates {
        let _ = std::fs::remove_file(&object_path);
        let mut command = Command::new(windres);
        if let Some(target_arg) = target_arg {
            command.arg(target_arg);
        }
        let status = command
            .arg("-O")
            .arg("coff")
            .arg("-i")
            .arg(&rc_path)
            .arg("-o")
            .arg(&object_path)
            .status();
        if !matches!(status, Ok(exit) if exit.success()) {
            continue;
        }
        let object_machine = std::fs::read(&object_path)
            .ok()
            .and_then(|bytes| Some(u16::from_le_bytes([*bytes.first()?, *bytes.get(1)?])));
        if object_machine == Some(coff_machine) {
            println!("cargo:rustc-link-arg-bins={}", object_path.display());
            return;
        }
        println!(
            "cargo:warning={} wrote an object for another machine (expected={coff_machine:#06x}, actual={object_machine:#06x?}); trying the next tool",
            windres.display()
        );
    }
    let _ = std::fs::remove_file(&object_path);
    println!(
        "cargo:warning=no working windres found; the exe works but has no icon or version info"
    );
}
