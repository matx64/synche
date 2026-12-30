use std::process::Command;

const RELEASE_URL: &str = "https://github.com/matx64/synche/releases/latest/download";

pub fn update() -> Result<(), String> {
    let base = std::env::var("SYNCHE_DOWNLOAD_URL").unwrap_or_else(|_| RELEASE_URL.to_string());
    let script = platform::download(&format!("{base}/{}", platform::SCRIPT_NAME))?;
    platform::run(&script, None)
}

pub fn uninstall() -> Result<(), String> {
    platform::run(platform::SCRIPT, Some(platform::UNINSTALL))
}

fn finish(mut command: Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|e| format!("could not run the installer: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("the installer failed".to_string())
    }
}

fn fetched(mut command: Command, url: &str) -> Result<String, String> {
    let output = command
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|e| format!("could not download {url}: {e}"))?;
    if !output.status.success() {
        return Err(format!("could not download {url}"));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("{url} is not a script"))
}

#[cfg(unix)]
mod platform {
    use std::process::Command;

    pub const SCRIPT_NAME: &str = "install.sh";
    pub const SCRIPT: &str = include_str!("../../packaging/install.sh");
    pub const UNINSTALL: &str = "--uninstall";

    pub fn download(url: &str) -> Result<String, String> {
        let mut command = Command::new("curl");
        command.args(["-fsSL", "--retry", "3", url]);
        super::fetched(command, url)
    }

    pub fn run(script: &str, arg: Option<&str>) -> Result<(), String> {
        let mut command = Command::new("sh");
        command.args(["-c", script, SCRIPT_NAME]).args(arg);
        super::finish(command)
    }
}

#[cfg(windows)]
mod platform {
    use std::process::Command;

    pub const SCRIPT_NAME: &str = "install.ps1";
    pub const SCRIPT: &str = include_str!("../../packaging/install.ps1");
    pub const UNINSTALL: &str = "-Uninstall";

    pub fn download(url: &str) -> Result<String, String> {
        let mut command = Command::new("curl.exe");
        command.args(["-fsSL", "--retry", "3", url]);
        super::fetched(command, url)
    }

    pub fn run(script: &str, arg: Option<&str>) -> Result<(), String> {
        let call = format!(
            "& ([scriptblock]::Create($env:SYNCHE_SCRIPT)) {}",
            arg.unwrap_or_default()
        );
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-Command", &call])
            .env("SYNCHE_SCRIPT", script)
            .env("SYNCHE_CLI_PID", std::process::id().to_string())
            .env_remove("PSModulePath");
        super::finish(command)
    }
}
