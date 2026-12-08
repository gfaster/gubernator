
// See for reference: https://docs.rs/quick-xml/0.39.3/quick_xml/de/index.html

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::sel_expr::MachineSel;

/// Working directory the job will be run in
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkingDir {
    /// Straight up in the home directory. Not recommended if the job does any writes in the cwd.
    Home,
    /// Sets the working directory to root, so most writes will fail
    Root,
    /// Creates a temporary dir that will be cleaned up after exit. For potentially large dirs.
    ///
    /// Needed because on modern Linux systems, /tmp/ is often mounted as a tmpfs
    ManagedTempdir,
    /// Creates a tempdir in [`std::env::temp_dir()`] that will be cleaned up after exit
    Tempdir,
    /// Corresponds to `DynamicUser` setting in `systemd.exec(5)`
    DynamicUser,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Exec {
    pub executable: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv0: Option<String>,
    pub argv: Vec<String>,
}

impl Exec {
    pub fn bash_script(script: impl AsRef<str>) -> Self {
        Exec { 
            executable: "/usr/bin/env".into(),
            argv0: None,
            argv: vec!["bash".into(), "-c".into(), script.as_ref().into()]
        }
    }
}

impl fmt::Debug for Exec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            f.debug_struct("Exec").field("executable", &self.executable).field("argv0", &self.argv0).field("argv", &self.argv).finish()
        } else {
            let exe = self.argv0.as_deref().unwrap_or(&self.executable);
            write!(f, "{exe:?}")?;
            for arg in &self.argv {
                write!(f, " {arg:?}")?;
            }
            Ok(())
        }
    }
}

/// Client -> Coordinator
#[derive(Debug, Serialize, Deserialize)]
pub struct JobDescription {
    pub machine_sel: MachineSel,
    pub working_dir: WorkingDir,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dir_contents: Vec<DirContents>,
    pub exec: Exec
}

/// Coordinator -> Node
#[derive(Debug, Serialize, Deserialize)]
pub struct JobDispatch {
    pub working_dir: WorkingDir,
    pub exec: Exec,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dir_contents: Vec<DirContents>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirContents {
    #[serde(rename="@name")]
    pub name: String,
    #[serde(rename="@src")]
    pub src: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub listing: Vec<FileIntegrity>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileIntegrity {
    #[serde(rename="@path")]
    pub path: String,
    #[serde(rename="$value")]
    pub sri: String
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_dir_contents() {
        let contents = DirContents {
            name: ".".into(),
            src: "https://example.com".into(),
            listing: vec![
                FileIntegrity { path: "index.html".into(), sri: "sha512-aaaaa".into() }
            ],
        };

        let xml = quick_xml::se::to_string_with_root("dir_content", &contents).unwrap();

        let expected = r##"<dir_content name="." src="https://example.com"><listing path="index.html">sha512-aaaaa</listing></dir_content>"##;

        assert_eq!(xml, expected);
    }

    #[test]
    fn xml_dir_deser() {
        let xml = r##"<dir_content name="." src="https://example.com"><listing path="index.html">sha512-aaaaa</listing></dir_content>"##;
        let contents: DirContents = quick_xml::de::from_str(xml).unwrap();
        assert_eq!(contents.name, ".");
        assert_eq!(contents.src, "https://example.com");
        assert_eq!(contents.listing.len(), 1);
        assert_eq!(contents.listing[0].path, "index.html");
        assert_eq!(contents.listing[0].sri, "sha512-aaaaa");
    }
}
