//! The marker on STATE that says what the next boot does before its services
//! start. The brain writes it for `/backup create` and `/backup restore`,
//! embrad reads it, and the updater writes it when a restore begins to
//! replace STATE and DATA: a boot that finds it there after a power cut
//! finishes that restore before anything else.
//!
//! Its text is `key=value` lines, and a reader passes over a key it does not
//! know. To a release from before a restore was marked as begun, in the
//! machine's other slot, the marker is a restore to be run, and it runs it.

use std::io;
use std::path::Path;

/// The marker's name on STATE. No snapshot holds it, and a restore leaves it
/// in place while it empties the rest.
pub const MARKER_NAME: &str = "next-boot";
pub const MARKER_PATH: &str = "/embra/state/next-boot";

/// What the next boot does before its services start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scheduled {
    /// A snapshot under `label`, then the services.
    Snapshot { label: String },
    /// A restore of the backup `name`, then a reboot.
    Restore { name: String },
    /// A restore of `name` that has begun and has not ended: STATE and DATA
    /// are partly replaced, and nothing may start on them.
    BegunRestore { name: String },
}

impl Scheduled {
    /// The marker's text.
    pub fn text(&self) -> String {
        match self {
            Scheduled::Snapshot { label } => format!("mode=snapshot\nlabel={label}\n"),
            Scheduled::Restore { name } => format!("mode=restore\nname={name}\n"),
            Scheduled::BegunRestore { name } => format!("mode=restore\nname={name}\nbegun=1\n"),
        }
    }

    /// The job a marker's text names, if any: `mode=snapshot` with `label=`
    /// (`scheduled` without one), or `mode=restore` with `name=`.
    pub fn parse(text: &str) -> Option<Scheduled> {
        let field = |key: &str| {
            text.lines()
                .filter_map(|line| line.split_once('='))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        match field("mode").as_deref() {
            Some("snapshot") => Some(Scheduled::Snapshot { label: field("label").unwrap_or_else(|| "scheduled".into()) }),
            Some("restore") => {
                let name = field("name")?;
                Some(if field("begun").as_deref() == Some("1") { Scheduled::BegunRestore { name } } else { Scheduled::Restore { name } })
            }
            _ => None,
        }
    }

    /// The job the marker at `path` names; none without a marker. One that is
    /// there and cannot be read is an error and never none: it may be the
    /// mark of a restore that has begun, whose machine starts no service.
    pub fn read_from(path: &Path) -> io::Result<Option<Scheduled>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Scheduled::parse(&text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write the marker whole, and see it on the disk.
    pub fn write_to(&self, path: &Path) -> io::Result<()> {
        crate::whole::write_through(path, self.text().as_bytes())
    }

    /// One phrase for the operator.
    pub fn describe(&self) -> String {
        match self {
            Scheduled::Snapshot { label } => format!("a snapshot \"{label}\" of STATE and DATA"),
            Scheduled::Restore { name } => format!("a restore of \"{name}\""),
            Scheduled::BegunRestore { name } => format!("the rest of the restore of \"{name}\""),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What one program writes the others read, and a restore that has begun
    /// is a restore to a release that does not know the word.
    #[test]
    fn a_marker_names_its_job_or_nothing() {
        let name = "2026-11-05_101200_manual";
        for job in [Scheduled::Snapshot { label: "nightly".into() }, Scheduled::Restore { name: name.into() }, Scheduled::BegunRestore { name: name.into() }] {
            assert_eq!(Scheduled::parse(&job.text()), Some(job));
        }
        assert_eq!(Scheduled::parse("mode=snapshot\n"), Some(Scheduled::Snapshot { label: "scheduled".into() }));
        assert_eq!(Scheduled::parse(" mode = restore \n name = x \n"), Some(Scheduled::Restore { name: "x".into() }));
        for nothing in ["mode=restore\n", "mode=restore\nname=\n", "mode=restore\nbegun=1\n", "mode=dance\n", "name=x\n", "nothing", ""] {
            assert_eq!(Scheduled::parse(nothing), None, "{nothing:?}");
        }
        let begun = Scheduled::BegunRestore { name: name.into() }.text();
        assert_eq!(begun.lines().filter(|line| !line.starts_with("begun=")).map(|line| format!("{line}\n")).collect::<String>(), Scheduled::Restore { name: name.into() }.text());

        let dir = std::env::temp_dir().join(format!("embra-boot-next-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(MARKER_NAME);
        assert_eq!(Scheduled::read_from(&path).unwrap(), None);
        for job in [Scheduled::Restore { name: name.into() }, Scheduled::BegunRestore { name: name.into() }] {
            job.write_to(&path).unwrap();
            assert_eq!(Scheduled::read_from(&path).unwrap(), Some(job), "the later one takes the earlier one's place");
        }
        // One that is there and does not read is not none.
        std::fs::write(&path, b"mode=restore\nname=\xff\nbegun=1\n").unwrap();
        assert!(Scheduled::read_from(&path).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing is left beside it");
        assert!(Path::new(MARKER_PATH).ends_with(MARKER_NAME));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
