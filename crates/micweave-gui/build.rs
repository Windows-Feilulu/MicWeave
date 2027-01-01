//! Windows 资源：把统一图标（`packaging/windows/micweave.ico`）与版本信息嵌进 exe。
//!
//! 图标唯一的源是 `packaging/icons/micweave-256.png`，由
//! `tools/icons/generate-icons.ps1` 派生出 .ico（Windows）、.icns（macOS）与
//! Android mipmap，不要各平台各画一套。
//!
//! rc.exe 来自 Windows SDK；找不到时只告警不失败（macOS/Linux 上本来也没有）。

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/windows/micweave.ico");
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("../../packaging/windows/micweave.ico");
        res.set("ProductName", "MicWeave");
        res.set("FileDescription", "MicWeave 音频路由与回声消除");
        if let Err(e) = res.compile() {
            println!("cargo:warning=cannot embed windows icon/version resource: {e}");
        }
    }
}
