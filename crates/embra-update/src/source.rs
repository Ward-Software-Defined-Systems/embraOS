//! Where the manifests come from: `--source`, else the operator's STATE
//! drop-in, else the GitHub releases of the public mirror. The rootfs is
//! fetched from the same base under the name the manifest gives, never from
//! a URL inside the manifest, so a mirror behind the operator's CA serves
//! the same signed manifest.

use std::path::Path;

use embra_boot::update_source;

pub const DEFAULT_SOURCE: &str = "https://github.com/Ward-Software-Defined-Systems/embraOS/releases/latest/download";
pub const STATE_SOURCE_FILE: &str = update_source::PATH;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub base: String,
}

/// Whether the updater fetches from `url`: `update_source::allowed`, asked
/// of the URL as the HTTP client reads it.
pub fn allowed(url: &str) -> Result<(), String> {
    update_source::written_plainly(url)?;
    allowed_url(&reqwest::Url::parse(url).map_err(|e| update_source::no_url(&e.to_string()))?)
}

/// [`allowed`], for a URL that is read already.
pub fn allowed_url(url: &reqwest::Url) -> Result<(), String> {
    update_source::allowed(url.scheme(), url.host_str().unwrap_or_default(), !url.username().is_empty() || url.password().is_some())
}

/// The base, its trailing slash dropped; a `--tag` rewrites a GitHub
/// `releases/latest/download` base to that release's own.
pub fn resolve(flag: Option<&str>, tag: Option<&str>, state_file: &Path) -> Result<Source, String> {
    let mut base = match flag {
        Some(f) => f.trim().to_string(),
        // The default is for a machine without a source of its own. One that is there and does not read is the
        // operator's: who set a mirror did not mean GitHub to be asked in its place.
        None => match std::fs::read_to_string(state_file) {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            Ok(_) => DEFAULT_SOURCE.to_string(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DEFAULT_SOURCE.to_string(),
            Err(e) => return Err(format!("the operator's update source ({}) could not be read ({e}), and nothing else is asked in its place", state_file.display())),
        },
    };
    while base.ends_with('/') {
        base.pop();
    }
    allowed(&base)?;
    if let Some(t) = tag {
        if !t.starts_with('v') || t.contains('/') || t.contains("..") {
            return Err(format!("not a release tag: {t}"));
        }
        if let Some(repo) = base.strip_suffix("/releases/latest/download") {
            base = format!("{repo}/releases/download/{t}");
        }
    }
    Ok(Source { base })
}

impl Source {
    pub fn manifest_url(&self, arch: &str, engine: &str) -> String {
        format!("{}/embraos-{arch}-{engine}.manifest.json", self.base)
    }

    pub fn signature_url(&self, arch: &str, engine: &str) -> String {
        format!("{}.sig", self.manifest_url(arch, engine))
    }

    pub fn rootfs_url(&self, file: &str) -> String {
        format!("{}/{file}", self.base)
    }

    /// The base as it is shown to anyone but the operator who set it:
    /// without the credentials a source of the operator's own may carry
    /// before its host (`https://user:secret@host/…`).
    pub fn shown(&self) -> String {
        update_source::without_credentials(&self.base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_drop_in_overrides_the_default_and_a_tag_rewrites_the_github_base() {
        let none = Path::new("/nonexistent/update-source");
        let s = resolve(None, None, none).unwrap();
        assert_eq!(s.base, DEFAULT_SOURCE);
        assert_eq!(s.manifest_url("x86_64", "fjall"), format!("{DEFAULT_SOURCE}/embraos-x86_64-fjall.manifest.json"));
        assert_eq!(s.signature_url("x86_64", "fjall"), format!("{DEFAULT_SOURCE}/embraos-x86_64-fjall.manifest.json.sig"));
        let s = resolve(None, Some("v0.24.0-phase2"), none).unwrap();
        assert_eq!(s.base, "https://github.com/Ward-Software-Defined-Systems/embraOS/releases/download/v0.24.0-phase2");
        assert_eq!(s.rootfs_url("f.squashfs"), format!("{}/f.squashfs", s.base));
        let file = std::env::temp_dir().join(format!("embra-update-source-{}", std::process::id()));
        std::fs::write(&file, "https://gitlab.ops.example/api/v4/projects/2/packages/generic/embraos/latest/\n").unwrap();
        let s = resolve(None, None, &file).unwrap();
        assert_eq!(s.base, "https://gitlab.ops.example/api/v4/projects/2/packages/generic/embraos/latest");
        let s = resolve(None, Some("v1.0.0"), &file).unwrap();
        assert_eq!(s.base, "https://gitlab.ops.example/api/v4/projects/2/packages/generic/embraos/latest", "a tag rewrites GitHub's base only");
        assert_eq!(resolve(Some("https://mirror.example/x/"), None, &file).unwrap().base, "https://mirror.example/x");
        assert!(resolve(None, Some("../x"), none).is_err());
        // The operator's file is there and does not read (a directory in its place: root reads none either): GitHub is not asked in its place.
        std::fs::write(&file, " \n").unwrap();
        assert_eq!(resolve(None, None, &file).unwrap().base, DEFAULT_SOURCE, "an empty one is none");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let why = resolve(None, None, &file).unwrap_err();
        assert!(why.contains("could not be read") && why.contains(file.to_str().unwrap()), "{why}");
        assert_eq!(resolve(Some("https://mirror.example/x/"), None, &file).unwrap().base, "https://mirror.example/x", "one that is named on the line is asked");
        std::fs::remove_dir(&file).unwrap();
    }

    #[test]
    fn a_source_is_shown_without_the_credentials_before_its_host() {
        let shown = |base: &str| Source { base: base.to_string() }.shown();
        assert_eq!(shown(DEFAULT_SOURCE), DEFAULT_SOURCE);
        assert_eq!(shown("https://user:secret@mirror.example/embraos"), "https://mirror.example/embraos");
        assert_eq!(shown("https://token@mirror.example:8443/x"), "https://mirror.example:8443/x");
        assert_eq!(shown("http://10.0.0.5:8080/u"), "http://10.0.0.5:8080/u");
        // An at sign in the path is the path's own.
        assert_eq!(shown("https://mirror.example/a@b/latest"), "https://mirror.example/a@b/latest");
        assert_eq!(shown("https://u:p@mirror.example/a@b"), "https://mirror.example/a@b");
    }

    #[test]
    fn an_http_source_is_accepted_for_a_private_host_only() {
        assert!(allowed("http://10.0.0.5:8080/updates").is_ok());
        assert!(allowed("http://192.168.1.9/u").is_ok());
        assert!(allowed("http://localhost:9000").is_ok());
        assert!(allowed("http://example.com/u").is_err());
        assert!(allowed("http://8.8.8.8/u").is_err());
        assert!(allowed("ftp://x").is_err());
        assert!(allowed("https://").is_err());
        assert!(allowed("https://example.com").is_ok());
        // One the client reads as another text than it looks: the user and
        // the password would be shown with it.
        for odd in ["https://deploy:open sesame@mirror.example/u", "https:/deploy:sesame@mirror.example/u"] {
            assert!(allowed(odd).is_err_and(|why| why.contains("%20") && !why.contains("sesame")), "{odd}");
        }
    }

    /// The address of an `http://` source is its host, as the client reads
    /// the URL: what stands before an at sign is a user's name, and the
    /// request goes to the host behind it. A user and a password are sent
    /// over TLS alone, and a source that is no URL is refused without a word
    /// of it: the sign the parser stops at may be in the password.
    #[test]
    fn an_http_source_is_judged_by_the_host_it_reaches() {
        for elsewhere in [
            "http://10.0.2.100:x@mirror.example/u",
            "http://10.0.2.100@mirror.example/u",
            "http://localhost:9000@mirror.example/u",
            "http://deploy:s3cret@127.0.0.1:8080/u",
        ] {
            let why = allowed(elsewhere).expect_err(elsewhere);
            assert!(why.contains("no user and no password") && !why.contains("s3cret"), "{elsewhere}: {why}");
        }
        assert!(allowed("https://deploy:s3cret@mirror.example/u").is_ok());
        assert!(allowed("https://deploy:open%2Fsesame@mirror.example/u").is_ok());
        let why = allowed("https://deploy:open/sesame@mirror.example/u").unwrap_err();
        assert!(why.contains("no URL") && why.contains("%2F") && !why.contains("open") && !why.contains("sesame"), "{why}");
    }
}
