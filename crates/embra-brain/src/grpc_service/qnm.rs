//! `/qnm`: embraOS-QNM (experimental), the operator's switches.
//!
//! One record on STATE holds them (`embra_boot::qnm::SETTINGS_PATH`): whether
//! the QNM service runs, and which of its four parts may change a turn.
//! This command writes it; embrad follows the first switch within its tick,
//! and the brain reads the others where a part would act
//! (`crate::qnm::in_force`). Everything is off until the operator switches
//! it on, and no tool of the intelligence's writes the record.

use std::path::Path;

use tokio::sync::mpsc;
use tonic::Status;

use embra_boot::qnm::{self, Part, ServiceState, Settings, Standing as Said};
use embra_common::proto::brain::{conversation_response, ConversationResponse, SystemMessage, SystemMessageType};

use crate::qnm::{QnmClientCountersSnapshot, Standing};

const USAGE: &str = "Usage: /qnm | /qnm on | /qnm off | /qnm readout|foresight|gate|upkeep on|off";

/// What a part does when it is in force, in the operator's words.
pub(crate) const fn does(part: Part) -> &'static str {
    match part {
        Part::Readout => "a block in front of your message tells the intelligence how the QNM service stands",
        Part::Foresight => "memories the QNM service predicts join what retrieval found for a message",
        Part::Gate => "a tool call the QNM service scores past its bounds is refused, and one it is unsure of is judged against the soul first",
        Part::Upkeep => "memories of the session are promoted and older ones marked superseded when the QNM service says a stretch of the conversation ended",
    }
}

/// What the service is and does while it is on, said where it is switched.
const WHAT_IT_DOES: &str = "The QNM service works from the sealed soul: it is told of turns, memories and tool calls (figures made from a text, never the text), scores each tool call that changes or sends something, and learns from the calls it scored while every session is idle. It changes nothing of what a turn is sent or does until one of its parts is switched on; a call it scores waits for the score first (up to 250 ms, and up to half a second more at a first connection).";

/// How the service stands, in a sentence.
fn service_says(standing: &Standing) -> String {
    if let Some(why) = &standing.unread {
        return format!("Its settings could not be read ({why}), so nothing is switched on. /qnm on writes them anew and keeps the file that did not read beside them.");
    }
    if !standing.settings.on {
        return "The QNM service is not started. /qnm on starts it.".to_string();
    }
    let Some(status) = &standing.status else {
        return "It is switched on, and embrad's record of the QNM service is not there.".to_string();
    };
    let because = |lead: &str| match status.reason.as_deref() {
        Some(why) => format!("{lead}: {why}."),
        None => format!("{lead}."),
    };
    match (status.state, &status.said) {
        (ServiceState::Off, _) => "It is switched on, and embrad starts the QNM service within a few seconds.".to_string(),
        (ServiceState::Disabled, _) => "It is switched on, and off for this boot on the kernel line (embra.qnm=0): the QNM service runs from a boot without that word.".to_string(),
        (ServiceState::Waiting, _) => "It is switched on, and the QNM service waits for a soul: it is started once one is sealed.".to_string(),
        (ServiceState::Starting, _) => because("The QNM service is starting"),
        (ServiceState::Halted, _) => because("The QNM service is stopped"),
        (ServiceState::Unavailable, _) => because("The QNM service cannot be started"),
        (ServiceState::Running, None) => "The QNM service runs and has not said yet how it stands.".to_string(),
        (ServiceState::Running, Some(said)) => {
            let kept = format!("{} recorded tool call{} kept to learn from, {} nodes in its graph", said.ring, if said.ring == 1 { "" } else { "s" }, said.nodes);
            match said.standing {
                Said::Standby => format!("The QNM service runs and stands by: {}.", said.reason.as_deref().unwrap_or("it has nothing to work from")),
                Said::Unadmitted => format!("The QNM service runs. No learned model is admitted yet (generation 0; {kept})."),
                Said::Admitted => format!("The QNM service runs on the learned model of generation {} ({kept}).", said.generation),
                Said::Degraded => format!("The QNM service runs on a new model: its stored ones could not be read ({kept})."),
            }
        }
    }
}

/// One part's line of the listing.
fn part_line(part: Part, standing: &Standing) -> String {
    let stands = match (standing.settings.part(part), standing.in_force(part)) {
        (false, _) => "off",
        (true, true) => "on, in force",
        (true, false) if !standing.settings.on => "on, and does nothing while embraOS-QNM is off",
        (true, false) if standing.status.as_ref().is_some_and(|status| status.state == ServiceState::Disabled) => "on, and does nothing in a boot with embra.qnm=0",
        (true, false) if standing.stands_by() => "on, and does nothing while the QNM service stands by",
        (true, false) if standing.works() => "on, and waits for an admitted model",
        (true, false) => "on, and waits for the QNM service",
    };
    format!("  {:<9}  {stands}: {}", part.as_str(), does(part))
}

/// What the gate decided since the brain started, where it decided anything.
fn gate_line(counters: Option<&QnmClientCountersSnapshot>, standing: &Standing) -> Option<String> {
    let c = counters?;
    let scored = c.preflight_proceed + c.preflight_unadmitted_observe + c.preflight_escalate + c.preflight_hard_hold + c.preflight_prefer_alternative;
    if scored + c.preflight_unavailable == 0 {
        return None;
    }
    let took = if standing.in_force(Part::Gate) { "The gate is in force" } else { "The gate is not in force, so every call ran" };
    Some(format!(
        "Tool calls scored since the brain started: {scored} ({} to run, {} scored without an admitted model, {} to be judged first, {} to be refused); {} got no answer in time. {took}.",
        c.preflight_proceed + c.preflight_prefer_alternative,
        c.preflight_unadmitted_observe,
        c.preflight_escalate,
        c.preflight_hard_hold,
        c.preflight_unavailable,
    ))
}

/// `/qnm` alone: what is switched on, and how the service stands.
pub(crate) fn listing(standing: &Standing, counters: Option<&QnmClientCountersSnapshot>) -> String {
    let mut out = format!("embraOS-QNM (experimental): {}. {}\n", if standing.settings.on { "on" } else { "off" }, service_says(standing));
    out.push_str("Its parts, each off until you switch it on (/qnm <part> on|off):\n");
    for part in Part::ALL {
        out.push_str(&part_line(part, standing));
        out.push('\n');
    }
    if let Some(line) = gate_line(counters, standing) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(refused) = counters.map(|c| c.tellings_refused).filter(|refused| *refused > 0) {
        out.push_str(&format!("The service did not take {refused} of the brain's requests since the brain started: it had as much waiting as it holds, or held one to be against its rules.\n"));
    }
    out.push_str(WHAT_IT_DOES);
    out
}

/// The settings as they stand, for a command that changes them. Settings
/// that do not read are kept beside the ones about to be written, and the
/// change starts from everything off: nothing of a record this release
/// cannot read is taken for switched on.
fn to_change(path: &Path) -> Result<(Settings, Option<String>), String> {
    match qnm::read_settings(path) {
        Ok(settings) => Ok((settings, None)),
        Err(why) => match embra_boot::whole::set_aside(path) {
            Ok(aside) => Ok((Settings::default(), Some(format!(" The settings that did not read ({why}) are kept as {}.", aside.display())))),
            Err(e) => Err(format!("The settings could not be read ({why}) and could not be kept beside new ones ({e}); nothing was changed.")),
        },
    }
}

fn stored(path: &Path, settings: &Settings) -> Result<(), String> {
    qnm::write_settings(path, settings).map_err(|e| format!("The settings could not be stored ({e}); nothing was changed."))?;
    crate::qnm::standing_changed();
    Ok(())
}

/// What `/qnm` answers to `args`, with the settings at `settings_path` and
/// embrad's record at `status_path`.
pub(crate) fn qnm_answer(args: &str, settings_path: &Path, status_path: &Path, counters: Option<&QnmClientCountersSnapshot>) -> (String, SystemMessageType) {
    let words: Vec<&str> = args.split_whitespace().collect();
    let refused = |said: String| (said, SystemMessageType::Error);
    match words.as_slice() {
        [] => (listing(&Standing::read(settings_path, status_path), counters), SystemMessageType::Info),
        [switch @ ("on" | "off")] => {
            let on = *switch == "on";
            let (mut settings, aside) = match to_change(settings_path) {
                Ok(read) => read,
                Err(said) => return refused(said),
            };
            if settings.on == on && aside.is_none() {
                return (format!("embraOS-QNM is {switch} already. /qnm says how it stands."), SystemMessageType::Info);
            }
            settings.on = on;
            if let Err(said) = stored(settings_path, &settings) {
                return refused(said);
            }
            let said = if on {
                format!("embraOS-QNM (experimental) is switched on. embrad starts the QNM service within a few seconds, once a soul is sealed. {WHAT_IT_DOES} /qnm says how it stands.")
            } else {
                "embraOS-QNM is switched off. embrad ends the QNM service within a few seconds. What it learned under this soul is kept, and its parts keep their switches and do nothing while it is off.".to_string()
            };
            (format!("{said}{}", aside.unwrap_or_default()), SystemMessageType::Info)
        }
        [name, switch @ ("on" | "off")] if Part::parse(name).is_some() => {
            let (part, on) = (Part::parse(name).expect("it was just parsed"), *switch == "on");
            let (mut settings, aside) = match to_change(settings_path) {
                Ok(read) => read,
                Err(said) => return refused(said),
            };
            if settings.part(part) == on && aside.is_none() {
                return (format!("{name} is {switch} already. /qnm says how it stands."), SystemMessageType::Info);
            }
            settings.set(part, on);
            if let Err(said) = stored(settings_path, &settings) {
                return refused(said);
            }
            let said = if !on {
                format!("{name} is switched off: the QNM service changes nothing of a turn through it.")
            } else {
                let standing = Standing::read(settings_path, status_path);
                let waits = if standing.in_force(part) {
                    ""
                } else if !settings.on {
                    " It does nothing while embraOS-QNM is off: /qnm on."
                } else if standing.stands_by() {
                    " It does nothing while the QNM service stands by."
                } else if !standing.works() {
                    " It takes effect once the QNM service runs."
                } else {
                    " It takes effect once the QNM service has admitted a learned model."
                };
                format!("{name} is switched on: {}.{waits} /qnm {name} off ends it.", does(part))
            };
            (format!("{said}{}", aside.unwrap_or_default()), SystemMessageType::Info)
        }
        _ => refused(USAGE.to_string()),
    }
}

pub(super) async fn handle_qnm_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) {
    let counters = crate::qnm::counters();
    let (content, kind) = qnm_answer(args, Path::new(qnm::SETTINGS_PATH), Path::new(qnm::STATUS_PATH), counters.as_ref());
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: kind as i32 })),
        }))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_boot::qnm::Status;

    fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("embra-brain-qnm-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        (dir.join("state/qnm/settings"), dir.join("run/qnm-status"))
    }

    fn said(args: &str, paths: &(std::path::PathBuf, std::path::PathBuf)) -> String {
        qnm_answer(args, &paths.0, &paths.1, None).0
    }

    /// A machine nobody switched anything on at says so: off, every part
    /// off, and nothing is written by the asking.
    #[test]
    fn qnm_alone_on_a_machine_that_never_switched_it_on_says_off_and_writes_nothing() {
        let paths = scratch("never");
        let (text, kind) = qnm_answer("", &paths.0, &paths.1, None);
        assert_eq!(kind, SystemMessageType::Info);
        assert!(text.starts_with("embraOS-QNM (experimental): off. The QNM service is not started. /qnm on starts it.\n"), "{text}");
        for part in Part::ALL {
            assert!(text.contains(&format!("  {:<9}  off: {}", part.as_str(), does(part))), "{part:?}: {text}");
        }
        assert!(text.ends_with(WHAT_IT_DOES), "{text}");
        assert!(!text.contains("Tool calls scored"), "no call was scored: {text}");
        assert!(!paths.0.exists(), "a listing writes nothing");
    }

    /// The service's switch and each part's are written one at a time, the
    /// others as they were; a part switched on while the service is off
    /// does nothing and says so; and switching the service off keeps the
    /// parts' switches.
    #[test]
    fn each_switch_is_written_alone_and_a_part_does_nothing_while_the_service_is_off() {
        let paths = scratch("switches");
        assert!(said("gate on", &paths).starts_with("gate is switched on: a tool call the QNM service scores past its bounds is refused"), "{}", said("", &paths));
        assert!(said("gate on", &paths).starts_with("gate is on already."));
        assert_eq!(qnm::read_settings(&paths.0), Ok(Settings { gate: true, ..Settings::default() }));
        let listed = said("", &paths);
        assert!(listed.contains("  gate       on, and does nothing while embraOS-QNM is off: "), "{listed}");
        assert!(listed.starts_with("embraOS-QNM (experimental): off."), "a part's switch does not switch the service on: {listed}");

        assert!(said("on", &paths).starts_with("embraOS-QNM (experimental) is switched on. embrad starts the QNM service within a few seconds, once a soul is sealed."));
        assert_eq!(qnm::read_settings(&paths.0), Ok(Settings { on: true, gate: true, ..Settings::default() }));
        assert_eq!(said("on", &paths), "embraOS-QNM is on already. /qnm says how it stands.");
        for part in [Part::Readout, Part::Foresight, Part::Upkeep] {
            let text = said(&format!("{} on", part.as_str()), &paths);
            assert!(text.starts_with(&format!("{} is switched on: {}.", part.as_str(), does(part))), "{text}");
            assert!(text.ends_with(&format!("/qnm {} off ends it.", part.as_str())), "{text}");
        }
        assert_eq!(qnm::read_settings(&paths.0), Ok(Settings { on: true, readout: true, foresight: true, gate: true, upkeep: true }));

        assert!(said("off", &paths).starts_with("embraOS-QNM is switched off."));
        assert_eq!(qnm::read_settings(&paths.0), Ok(Settings { on: false, readout: true, foresight: true, gate: true, upkeep: true }), "the parts keep their switches");
        assert_eq!(said("readout off", &paths), "readout is switched off: the QNM service changes nothing of a turn through it.");
        assert_eq!(qnm::read_settings(&paths.0).map(|s| s.readout), Ok(false));
    }

    /// The listing says how the service stands from embrad's record: what a
    /// part waits for, which model is in use, why the service stands by or
    /// is stopped.
    #[test]
    fn the_listing_says_how_the_service_stands_and_what_each_part_waits_for() {
        let paths = scratch("stands");
        qnm::write_settings(&paths.0, &Settings { on: true, readout: true, gate: true, ..Settings::default() }).unwrap();
        let write = |status: &Status| qnm::write_status(&paths.1, status).unwrap();
        let said_of = |standing: Said, generation: u64, reason: Option<&str>| qnm::Said { standing, reason: reason.map(str::to_string), generation, ring: 14, nodes: 180 };

        assert!(said("", &paths).contains("embrad's record of the QNM service is not there"), "a machine without embrad");
        write(&Status::because(ServiceState::Waiting, "no soul is sealed yet: the service is started once one is"));
        let text = said("", &paths);
        assert!(text.starts_with("embraOS-QNM (experimental): on. It is switched on, and the QNM service waits for a soul"), "{text}");
        assert!(text.contains("  readout    on, and waits for the QNM service: ") && text.contains("  gate       on, and waits for the QNM service: "), "{text}");

        write(&Status::running(said_of(Said::Unadmitted, 0, None)));
        let text = said("", &paths);
        assert!(text.contains("The QNM service runs. No learned model is admitted yet (generation 0; 14 recorded tool calls kept to learn from, 180 nodes in its graph)."), "{text}");
        assert!(text.contains("  readout    on, in force: "), "the readout needs no admitted model: {text}");
        assert!(text.contains("  gate       on, and waits for an admitted model: "), "{text}");
        assert!(said("foresight on", &paths).contains("It takes effect once the QNM service has admitted a learned model."));

        write(&Status::running(said_of(Said::Admitted, 3, None)));
        let text = said("", &paths);
        assert!(text.contains("The QNM service runs on the learned model of generation 3 ("), "{text}");
        assert!(text.contains("  gate       on, in force: ") && text.contains("  foresight  on, in force: ") && text.contains("  upkeep     off: "), "{text}");

        write(&Status::running(said_of(Said::Standby, 0, Some("the sealed soul is a flat document, and embraOS-QNM works from a graph soul"))));
        let text = said("", &paths);
        assert!(text.contains("The QNM service runs and stands by: the sealed soul is a flat document, and embraOS-QNM works from a graph soul."), "{text}");
        assert!(text.contains("  readout    on, and does nothing while the QNM service stands by: ") && text.contains("  gate       on, and does nothing while the QNM service stands by: "), "{text}");
        assert!(said("upkeep on", &paths).contains("It does nothing while the QNM service stands by."));
        assert!(said("upkeep off", &paths).starts_with("upkeep is switched off"));
        write(&Status::because(ServiceState::Halted, "its invariant check failed 3 times in a row"));
        assert!(said("", &paths).contains("The QNM service is stopped: its invariant check failed 3 times in a row."));
        write(&Status::because(ServiceState::Disabled, "embraOS-QNM is switched off on the kernel line (embra.qnm=0)"));
        let text = said("", &paths);
        assert!(text.contains("off for this boot on the kernel line (embra.qnm=0)") && text.contains("  readout    on, and does nothing in a boot with embra.qnm=0: "), "{text}");
        // One recorded call is one call.
        write(&Status::running(qnm::Said { standing: Said::Unadmitted, reason: None, generation: 0, ring: 1, nodes: 101 }));
        assert!(said("", &paths).contains("(generation 0; 1 recorded tool call kept to learn from, 101 nodes in its graph)"));
    }

    /// What the gate decided is said once it decided anything, with whether
    /// a decision took effect.
    #[test]
    fn the_listing_counts_what_the_gate_decided_and_says_whether_it_took_effect() {
        let paths = scratch("gate");
        qnm::write_settings(&paths.0, &Settings { on: true, ..Settings::default() }).unwrap();
        qnm::write_status(&paths.1, &Status::running(qnm::Said { standing: Said::Admitted, reason: None, generation: 2, ring: 9, nodes: 40 })).unwrap();
        let counters = QnmClientCountersSnapshot { preflight_proceed: 5, preflight_unadmitted_observe: 12, preflight_escalate: 2, preflight_hard_hold: 1, preflight_unavailable: 3, ..Default::default() };
        let text = qnm_answer("", &paths.0, &paths.1, Some(&counters)).0;
        assert!(text.contains("Tool calls scored since the brain started: 20 (5 to run, 12 scored without an admitted model, 2 to be judged first, 1 to be refused); 3 got no answer in time. The gate is not in force, so every call ran."), "{text}");
        qnm::write_settings(&paths.0, &Settings { on: true, gate: true, ..Settings::default() }).unwrap();
        assert!(qnm_answer("", &paths.0, &paths.1, Some(&counters)).0.contains("The gate is in force."));
        // What the service did not take is said once there is any of it.
        assert!(!text.contains("did not take"), "{text}");
        let counters = QnmClientCountersSnapshot { tellings_refused: 3, ..counters };
        let text = qnm_answer("", &paths.0, &paths.1, Some(&counters)).0;
        assert!(text.contains("\nThe service did not take 3 of the brain's requests since the brain started: it had as much waiting as it holds, or held one to be against its rules.\n"), "{text}");
    }

    /// Settings this release cannot read switch nothing on, are said, and
    /// are kept beside the ones the next switch writes.
    #[test]
    fn settings_that_do_not_read_switch_nothing_on_and_are_kept_beside_new_ones() {
        let paths = scratch("unread");
        std::fs::create_dir_all(paths.0.parent().unwrap()).unwrap();
        std::fs::write(&paths.0, "qnm=on\ngate=on\nsteer=on\n").unwrap();
        let text = said("", &paths);
        assert!(text.starts_with("embraOS-QNM (experimental): off. Its settings could not be read (steer=on: not a setting this release knows), so nothing is switched on."), "{text}");
        let text = said("readout on", &paths);
        assert!(text.contains("The settings that did not read (steer=on: not a setting this release knows) are kept as ") && text.contains("settings.unread"), "{text}");
        assert_eq!(qnm::read_settings(&paths.0), Ok(Settings { readout: true, ..Settings::default() }), "the change starts from everything off");
        assert_eq!(std::fs::read_to_string(paths.0.with_file_name("settings.unread")).unwrap(), "qnm=on\ngate=on\nsteer=on\n");
    }

    /// Anything else is answered with the forms there are, and changes
    /// nothing.
    #[test]
    fn a_form_there_is_none_of_is_answered_with_the_usage() {
        let paths = scratch("usage");
        for args in ["maybe", "gate", "gate maybe", "steer on", "on now", "gate on now", "ON"] {
            assert_eq!(qnm_answer(args, &paths.0, &paths.1, None), (USAGE.to_string(), SystemMessageType::Error), "{args}");
        }
        assert!(!paths.0.exists());
        for part in Part::ALL {
            assert!(USAGE.contains(part.as_str()), "{part:?}");
        }
    }
}
