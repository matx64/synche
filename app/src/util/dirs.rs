use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct SyncheDirs {
    data: PathBuf,
    config: PathBuf,
    logs: PathBuf,
}

impl SyncheDirs {
    pub fn from_os() -> io::Result<Self> {
        let data = dirs::data_dir()
            .ok_or_else(|| io::Error::other("no data directory is available"))?
            .join("synche");
        let config = dirs::config_dir()
            .ok_or_else(|| io::Error::other("no config directory is available"))?
            .join("synche");
        let logs = dirs::data_dir()
            .ok_or_else(|| io::Error::other("no state directory is available"))?
            .join("synche")
            .join("logs");
        Ok(Self::build(data, config, logs))
    }

    pub fn rooted_at<P: AsRef<Path>>(root: P) -> io::Result<Self> {
        let root = root.as_ref();
        Ok(Self::build(
            root.join("data"),
            root.join("config"),
            root.join("logs"),
        ))
    }

    fn build(data: PathBuf, config: PathBuf, logs: PathBuf) -> Self {
        for dir in [&data, &config, &logs] {
            if let Err(e) = std::fs::create_dir_all(dir) {
                tracing::warn!("could not create {}: {e}", dir.display());
            }
        }
        Self { data, config, logs }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data
    }

    pub fn config_dir(&self) -> &Path {
        &self.config
    }

    pub fn log_dir(&self) -> &Path {
        &self.logs
    }
}
