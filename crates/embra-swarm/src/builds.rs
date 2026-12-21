//! One build: an epoch's machines all run one build.
//!
//! A machine's build is what its image's release stamp says of it
//! (`embra_boot::release::Release::swarm_build`: the workspace version and
//! the commit the image was built from, and when it was built for an image
//! no commit names whole), handed to the service by embrad. Its processor's
//! architecture and its storage engine are no part of it.
//!
//! A charter names the build it was formed under and every acceptance its
//! machine's. A machine of another build takes no charter and is named for
//! none, an answer of another build seals nothing, and a machine that
//! starts on another build than its epoch's takes no part in that epoch: it
//! is in none, and holds the epoch apart until a start on the epoch's build
//! takes it up again or its operator puts it away. A machine that does not
//! know its own build forms, joins and takes up no epoch. A charter a
//! release before this rule formed names no build, and no machine that
//! knows its own takes it up.

/// A build is said in this many bytes at most.
pub const BUILD_MAX_BYTES: usize = 96;

/// Why a machine that does not know its own build forms and joins nothing.
pub const UNKNOWN: &str = "this machine does not know its own build (its release stamp did not read): it forms, joins and takes up no epoch";

/// What every refusal for a build ends with.
pub const ONE_BUILD: &str = "an epoch's machines all run one build";

/// Whether `build` can be a build as a charter, an answer or a beacon says
/// it: printable ASCII and spaces, within its bound. Empty is said by a
/// release before builds were compared.
pub fn build_ok(build: &str) -> bool {
    build.len() <= BUILD_MAX_BYTES && build.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

/// Whether what is of build `theirs` (a charter, a machine heard) is of this
/// machine's build `mine`: this machine knows its own, and it is the same.
pub fn same_build(theirs: &str, mine: &str) -> bool {
    !mine.is_empty() && theirs == mine
}

/// A build as a sentence names it.
pub fn said(build: &str) -> String {
    if build.is_empty() { "no build (a release before builds were compared)".to_string() } else { format!("build {build}") }
}

/// Why a charter of build `theirs` is not one this machine (of `mine`)
/// takes. Said to the machine that sent it too, which cuts what another
/// machine says at 120 characters (`lobby`): this machine's build, the one
/// the other does not know, comes first.
pub fn not_this_build(theirs: &str, mine: &str) -> String {
    if mine.is_empty() {
        return UNKNOWN.to_string();
    }
    format!("this machine runs build {mine}, and the charter is of {}: {ONE_BUILD}", said(theirs))
}

/// Why a machine heard on the network (`name`, of `theirs`) is named for no
/// epoch formed here (of `mine`).
pub fn named_of_another_build(name: &str, theirs: &str, mine: &str) -> String {
    if mine.is_empty() {
        return UNKNOWN.to_string();
    }
    format!("{name} runs {}, and this machine runs build {mine}: {ONE_BUILD}", said(theirs))
}

/// Why the epoch this machine holds (of `theirs`) is not taken up at a
/// start on `mine`, and what takes it up or puts it away.
pub fn held_apart(theirs: &str, mine: &str) -> String {
    let at_a_start = "A start on the release it was formed under takes it up again (/update rollback, where the other slot holds that release); /swarm dismiss puts it away, and so does an epoch formed or joined here.";
    if mine.is_empty() {
        return format!("The epoch this machine holds is not taken up: {UNKNOWN}. {at_a_start}");
    }
    format!("The epoch this machine holds is of {}, and this machine runs build {mine}: it takes no part in it, since {ONE_BUILD}. {at_a_start}", said(theirs))
}

/// The build the tests' machines run: made up.
#[cfg(test)]
pub(crate) const TEST_BUILD: &str = "0.36.0-phase2 0a1b2c3d4e";

#[cfg(test)]
mod tests {
    use super::*;

    /// A build is a stamp's line: printable ASCII and spaces within its
    /// bound, or nothing from a release before builds were compared.
    #[test]
    fn a_build_is_printable_text_within_its_bound() {
        for good in ["", "0.36.0-phase2 5a5a5a5a5a", "0.36.0-phase2 5a5a5a5a5a-dirty 2026-12-21T15:40:00Z", &"x".repeat(BUILD_MAX_BYTES)] {
            assert!(build_ok(good), "{good:?}");
        }
        for bad in [&"x".repeat(BUILD_MAX_BYTES + 1), "0.36.0\n5a5a5a5a5a", "0.36.0\t1", "0.36.0 é", "a\u{7f}"] {
            assert!(!build_ok(bad), "{bad:?}");
        }
    }

    /// Two builds are one only when this machine knows its own and the
    /// other is the same: a release before builds were compared names
    /// none, and a machine without its stamp matches nothing, that release
    /// included.
    #[test]
    fn a_build_is_this_machines_only_when_it_is_known_and_the_same() {
        let mine = "0.36.0-phase2 5a5a5a5a5a";
        assert!(same_build(mine, mine));
        assert!(!same_build("0.36.0-phase2 3c3c3c3c3c", mine));
        assert!(!same_build("", mine), "a charter of a release before builds were compared");
        assert!(!same_build("", ""), "a machine that does not know its own build matches no build, an empty one included");
        assert!(!same_build(mine, ""));
    }

    /// Each refusal names both builds and the rule; one of a machine that
    /// does not know its own says that instead.
    #[test]
    fn each_refusal_names_both_builds_and_the_rule() {
        let (theirs, mine) = ("0.36.0-phase2 3c3c3c3c3c", "0.36.0-phase2 5a5a5a5a5a");
        for said in [not_this_build(theirs, mine), named_of_another_build("Aspen", theirs, mine), held_apart(theirs, mine)] {
            assert!(said.contains(theirs) && said.contains(mine) && said.contains(ONE_BUILD), "{said}");
        }
        assert!(not_this_build("", mine).contains("a release before builds were compared"));
        assert!(held_apart(theirs, mine).contains("/update rollback") && held_apart(theirs, mine).contains("/swarm dismiss"));
        for said in [not_this_build(theirs, ""), named_of_another_build("Aspen", theirs, "")] {
            assert_eq!(said, UNKNOWN);
        }
        assert!(held_apart(theirs, "").contains(UNKNOWN));
        // The inviter keeps what the invited machine says to 120
        // characters: this machine's build, the one the inviter does not
        // know, is in them, that of an image no commit names whole too.
        let dirty = "0.36.0-phase2 5a5a5a5a5a-dirty 2026-12-21T15:40:00Z";
        let told: String = not_this_build(theirs, dirty).chars().take(crate::lobby::RELAYED_MAX).collect();
        assert!(told.contains(dirty), "{told}");
        assert!(UNKNOWN.chars().count() <= crate::lobby::RELAYED_MAX, "said whole");
    }
}
