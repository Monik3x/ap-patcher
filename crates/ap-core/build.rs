//! Compiles the two embedded HybridCLR assemblies from `hotfix/*.cs`: the `Assembly-CSharp.dll`
//! loader shim (`CsHotfix.cs`) and the `ApPatcher.KiboHud.dll` runtime it loads. Uses the C#
//! compiler that ships in Windows, so no managed binary has to be checked in.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const RUNTIME_SOURCES: &[&str] = &[
    "HudRuntime.cs",
    "Config.cs",
    "GameReflect.cs",
    "HudCommon.cs",
    "HudRangeMod.cs",
    "CaptureBookMod.cs",
    "EggHudMod.cs",
];

fn main() {
    let hotfix_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("hotfix");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=AP_CSC");

    let csc = find_csc();
    let mscorlib = csc.with_file_name("mscorlib.dll");
    assert!(
        mscorlib.is_file(),
        "mscorlib.dll not found next to the C# compiler at {}",
        csc.display()
    );

    let stubs = hotfix_dir.join("stubs");
    let core_module = out_dir.join("UnityEngine.CoreModule.dll");
    let ui_module = out_dir.join("UnityEngine.UIModule.dll");
    compile(
        &csc,
        &core_module,
        &[&mscorlib],
        &[stubs.join("UnityEngine.CoreModule.cs")],
    );
    compile(
        &csc,
        &ui_module,
        &[&mscorlib, &core_module],
        &[stubs.join("UnityEngine.UIModule.cs")],
    );
    compile(
        &csc,
        &out_dir.join("Assembly-CSharp.dll"),
        &[&mscorlib, &core_module],
        &[hotfix_dir.join("CsHotfix.cs")],
    );
    let sources: Vec<PathBuf> = RUNTIME_SOURCES
        .iter()
        .map(|name| hotfix_dir.join(name))
        .collect();
    compile(
        &csc,
        &out_dir.join("ApPatcher.KiboHud.dll"),
        &[&mscorlib, &core_module, &ui_module],
        &sources,
    );
}

fn find_csc() -> PathBuf {
    if let Some(path) = env::var_os("AP_CSC") {
        let path = PathBuf::from(path);
        assert!(
            path.is_file(),
            "AP_CSC points at {}, which is not a file",
            path.display()
        );
        return path;
    }
    let windir = env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    let path = Path::new(&windir).join(r"Microsoft.NET\Framework64\v4.0.30319\csc.exe");
    assert!(
        path.is_file(),
        "the .NET Framework 4 C# compiler was not found at {}; set AP_CSC to a csc.exe that has mscorlib.dll next to it",
        path.display()
    );
    path
}

fn compile(csc: &Path, output: &Path, references: &[&Path], sources: &[PathBuf]) {
    let mut command = Command::new(csc);
    command.args([
        "/nologo",
        "/noconfig",
        "/nostdlib+",
        "/target:library",
        "/optimize+",
        "/warn:4",
        "/warnaserror+",
        "/codepage:65001",
        "/utf8output",
        "/nowin32manifest",
    ]);
    command.arg(format!("/out:{}", output.display()));
    for reference in references {
        command.arg(format!("/r:{}", reference.display()));
    }
    for source in sources {
        println!("cargo:rerun-if-changed={}", source.display());
        command.arg(source);
    }
    let result = command
        .output()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", csc.display()));
    assert!(
        result.status.success(),
        "compiling {} failed:\n{}{}",
        output.display(),
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}
