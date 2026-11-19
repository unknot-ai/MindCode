use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const INSTALLER: &str = include_str!("../../../public/cli/install.sh");
const BASE_URL: &str = "https://ai.taihua.site/cli";

#[derive(Debug, PartialEq)]
enum Method {
    Curl,
    Brew,
    Npm,
    Unknown,
}

fn validate_version(version: &str) -> Result<&str, String> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err("版本号必须为 X.Y.Z 或 vX.Y.Z".into());
    }
    Ok(version)
}

fn record(executable: &Path) -> PathBuf {
    executable.with_file_name(".mindcode-install")
}

fn detect(executable: &Path) -> Method {
    let components: Vec<_> = executable.iter().filter_map(|part| part.to_str()).collect();
    if components.contains(&"Cellar") || components.contains(&"Caskroom") {
        return Method::Brew;
    }
    if components.contains(&"node_modules") {
        return Method::Npm;
    }
    let marker = record(executable);
    let valid_record = std::fs::symlink_metadata(&marker)
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink());
    if valid_record
        && std::fs::read_to_string(marker).ok().as_deref()
            == Some(format!("mindcode-install-v1\ncurl\n{}\n", executable.display()).as_str())
    {
        Method::Curl
    } else {
        Method::Unknown
    }
}

fn check_target(executable: &Path) -> Result<&Path, String> {
    if executable.file_name().and_then(|name| name.to_str()) != Some("mindcode") {
        return Err("只支持管理名为 mindcode 的程序".into());
    }
    let metadata = std::fs::symlink_metadata(executable).map_err(|cause| cause.to_string())?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err("安装目标必须是普通文件".into());
    }
    match detect(executable) {
        Method::Curl => executable.parent().ok_or("无法确定安装目录".into()),
        Method::Brew => Err("检测到 Homebrew 安装，请使用原 Tap 的 brew upgrade / brew uninstall；不直接修改包管理器文件".into()),
        Method::Npm => Err("检测到 Node 包管理器安装，请使用原包管理器更新或卸载；不直接修改包管理器文件".into()),
        Method::Unknown => Err("无法确认安装来源（开发构建或旧版安装）。请手动管理；旧 curl 安装可重新运行官方安装脚本并指定原 --dir，补齐安装记录".into()),
    }
}

pub fn update() -> Result<u8, String> {
    let executable = std::env::current_exe().map_err(|cause| cause.to_string())?;
    let directory = check_target(&executable)?;
    let base = std::env::var("MINDCODE_BASE_URL").unwrap_or(BASE_URL.into());
    let output = Command::new("/usr/bin/curl")
        .args(["-fsSL", "--connect-timeout", "10", "--max-time", "30"])
        .arg(format!("{}/VERSION", base.trim_end_matches('/')))
        .current_dir("/")
        .output()
        .map_err(|cause| cause.to_string())?;
    if !output.status.success() {
        return Err("无法查询最新版本，安装未修改".into());
    }
    let version = validate_version(String::from_utf8_lossy(&output.stdout).trim())?.to_string();
    println!("安装位置：{}", executable.display());
    println!("版本：{} → {version}", env!("CARGO_PKG_VERSION"));
    if version == env!("CARGO_PKG_VERSION") {
        println!("已安装该版本，跳过更新。");
        return Ok(0);
    }
    let status = Command::new("/bin/bash")
        .args([
            "--noprofile",
            "--norc",
            "-c",
            INSTALLER,
            "mindcode-update",
            "--dir",
        ])
        .arg(directory)
        .arg("--version")
        .arg(version)
        .current_dir("/")
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .env_remove("MINDCODE_VERSION")
        .env("MINDCODE_NO_VERIFY", "0")
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .status()
        .map_err(|cause| format!("无法运行更新：{cause}"))?;
    if !status.success() {
        return Err("更新失败，请检查上方错误信息".into());
    }
    println!("已运行的后台进程仍使用旧版本；更新不会终止任务。");
    Ok(0)
}

pub fn uninstall() -> Result<u8, String> {
    let executable = std::env::current_exe().map_err(|cause| cause.to_string())?;
    check_target(&executable)?;
    println!("将删除程序：{}", executable.display());
    println!("将删除安装记录：{}", record(&executable).display());
    println!("配置、凭据、历史记录和工作区文件将保留；后台任务不会终止。");
    if !io::stdin().is_terminal() {
        return Err("卸载需要在交互终端中确认，未修改任何文件".into());
    }
    print!("确认卸载？[y/N] ");
    io::stdout().flush().map_err(|cause| cause.to_string())?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|cause| cause.to_string())?;
    if !matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
        println!("已取消。");
        return Ok(0);
    }
    remove(&executable)?;
    println!("卸载完成，用户数据已保留。");
    Ok(0)
}

fn remove(executable: &Path) -> Result<(), String> {
    check_target(executable)?;
    std::fs::remove_file(executable).map_err(|cause| cause.to_string())?;
    std::fs::remove_file(record(executable))
        .map_err(|cause| format!("程序已删除，但安装记录清理失败：{cause}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_only_numeric_release_versions() {
        for version in ["0.2.1", "v1.20.300"] {
            assert!(validate_version(version).is_ok());
        }
        for version in ["", "../1.2.3", "1.2", "1.2.3.4", "1.2.3-rc1", "1..3"] {
            assert!(validate_version(version).is_err(), "{version}");
        }
    }

    #[test]
    fn package_manager_layouts_are_not_directly_managed() {
        assert_eq!(
            detect(Path::new("/opt/homebrew/Cellar/mindcode/1/bin/mindcode")),
            Method::Brew
        );
        assert_eq!(
            detect(Path::new("/usr/lib/node_modules/mindcode/bin/mindcode")),
            Method::Npm
        );
        assert_eq!(detect(Path::new("/tmp/unknown/mindcode")), Method::Unknown);
    }

    #[test]
    fn uninstall_requires_matching_record_and_preserves_user_data() {
        let directory =
            std::env::temp_dir().join(format!("mindcode-uninstall-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let binary = directory.join("mindcode");
        let config = directory.join("config.toml");
        std::fs::write(&binary, "binary").unwrap();
        std::fs::write(&config, "preserved").unwrap();
        assert!(remove(&binary).is_err());
        std::fs::write(
            record(&binary),
            "mindcode-install-v1\ncurl\n/wrong/mindcode\n",
        )
        .unwrap();
        assert!(remove(&binary).is_err());
        std::fs::write(
            record(&binary),
            format!("mindcode-install-v1\ncurl\n{}\n", binary.display()),
        )
        .unwrap();
        remove(&binary).unwrap();
        assert!(!binary.exists());
        assert!(!record(&binary).exists());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "preserved");
        std::fs::remove_dir_all(directory).unwrap();
    }
}
