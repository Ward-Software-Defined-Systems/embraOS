//! The console login at a console: the question, its answers, `/login` and
//! `/lock`, on a login of the test's own.

use embra_boot::console_login::{self, Idle, Standing};
use embra_common::proto::brain::{SlashCommand, UserMessage};

use super::*;
use crate::login::test_support::scratch;

/// What a console was sent: a line, or a question (secret or not).
#[derive(Debug, PartialEq)]
enum Seen {
    Said(String),
    Asked { secret: bool, prompt: String, options: Vec<String> },
    /// The question asked last is over, unanswered.
    Ended,
}

fn drain(rx: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> Vec<Seen> {
    let mut seen = Vec::new();
    while let Ok(Ok(frame)) = rx.try_recv() {
        match frame.response_type {
            Some(conversation_response::ResponseType::System(m)) => seen.push(Seen::Said(m.content)),
            Some(conversation_response::ResponseType::Setup(p)) => seen.push(Seen::Asked {
                secret: p.field_type == SetupFieldType::Secret as i32,
                prompt: p.prompt,
                options: p.options,
            }),
            Some(conversation_response::ResponseType::SetupEnded(_)) => seen.push(Seen::Ended),
            _ => {}
        }
    }
    seen
}

fn secret(prompt: &str) -> Seen {
    Seen::Asked { secret: true, prompt: prompt.to_string(), options: Vec::new() }
}

fn message(text: &str) -> ConversationRequest {
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::UserMessage(UserMessage {
            content: text.to_string(),
            ..Default::default()
        })),
    }
}

fn command(name: &str, args: &str) -> ConversationRequest {
    ConversationRequest { request_type: Some(conversation_request::RequestType::SlashCommand(SlashCommand { command: name.to_string(), args: args.to_string() })) }
}

const PASS: &str = "open sesame now";

/// `/login` says since when a passphrase is set: another idle time is not
/// another passphrase.
#[tokio::test]
async fn another_idle_time_leaves_the_day_the_passphrase_was_set() {
    let (login, root) = scratch("since");
    login.set(PASS, Idle::After(30)).await.unwrap();
    let Standing::Set { hash, idle, .. } = login.standing() else { panic!("it is set") };
    embra_boot::console_login::write(&root.join("state/console-login"), &Standing::Set { hash: hash.clone(), idle, at: 1_764_970_000 }).unwrap();
    login.set_idle(Idle::After(12)).unwrap();
    assert_eq!(login.standing(), Standing::Set { hash, idle: Idle::After(12), at: 1_764_970_000 });
}

#[tokio::test]
async fn two_answers_that_differ_set_nothing_and_both_are_asked_again() {
    let (login, _root) = scratch("differ");
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(64);
    flow.command("/login", "set", &tx).await;
    assert!(flow.take(&message(PASS), &tx).await);
    assert!(flow.take(&message("open sesame now!"), &tx).await);
    assert_eq!(login.standing(), Standing::Unset, "nothing was set");
    assert_eq!(drain(&mut rx), [secret(NEW_PROMPT), secret(AGAIN_PROMPT), Seen::Said(DIFFER.to_string()), secret(NEW_PROMPT)]);
    // A refused one is said, and asked again.
    assert!(flow.take(&message("short"), &tx).await);
    assert!(matches!(&drain(&mut rx)[..], [Seen::Said(why), s] if why.contains("at least 8 characters") && *s == secret(NEW_PROMPT)));
    // Both again, the same: set.
    assert!(flow.take(&message(PASS), &tx).await);
    assert!(flow.take(&message(PASS), &tx).await);
    assert!(matches!(login.standing(), Standing::Set { idle: Idle::After(30), .. }));
    assert_eq!(login.check(PASS).await, crate::login::Checked::Right);
    assert!(!flow.take(&message("the next message"), &tx).await, "the question is closed");
}

/// No console sends an empty line: the way back from the passphrase to the
/// choice is a word, and the prompt names it.
#[tokio::test]
async fn the_word_back_leads_from_the_passphrase_to_the_choice() {
    let (login, _root) = scratch("back");
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(64);
    flow.after_attach(&tx, false).await;
    let choice = drain(&mut rx);
    for answer in ["back", " Back "] {
        assert!(flow.take(&message(SET_ONE), &tx).await);
        assert_eq!(drain(&mut rx), [secret(NEW_PROMPT)]);
        assert!(NEW_PROMPT.contains("The word back goes back."));
        assert!(flow.take(&message(answer), &tx).await);
        assert_eq!(drain(&mut rx), choice, "{answer:?}");
    }
    assert!(flow.take(&message(NO_LOGIN), &tx).await);
    assert!(matches!(login.standing(), Standing::Off { .. }));
    // It is no passphrase that is refused by it.
    assert!(embra_tools_core::login::refusal("back").is_some());
}

#[tokio::test]
async fn a_passphrase_set_at_another_console_is_not_replaced_by_a_late_answer() {
    let (login, _root) = scratch("late");
    let (here, there) = (Flow::of(login.clone()), Flow::of(login.clone()));
    let (tx, mut rx) = mpsc::channel(64);
    here.command("/login", "set", &tx).await;
    assert!(here.take(&message("first console's one"), &tx).await);
    // Another console sets one meanwhile.
    there.command("/login", "set", &tx).await;
    assert!(there.take(&message(PASS), &tx).await);
    assert!(there.take(&message(PASS), &tx).await);
    let _ = drain(&mut rx);
    // This console's second answer keeps the other's passphrase.
    assert!(here.take(&message("first console's one"), &tx).await);
    assert_eq!(drain(&mut rx), [Seen::Said(KEPT.to_string())]);
    assert_eq!(login.check(PASS).await, crate::login::Checked::Right);
    // "No login" is such an answer too, where nothing was settled when this
    // console was asked: at the question, and at `/login set`.
    for by_command in [false, true] {
        let (login, _root) = scratch("late-off");
        let flow = Flow::of(login.clone());
        if by_command {
            flow.command("/login", "set", &tx).await;
        } else {
            flow.after_attach(&tx, false).await;
            assert!(flow.take(&message(SET_ONE), &tx).await);
        }
        assert!(flow.take(&message("first console's one"), &tx).await);
        login.turn_off().unwrap();
        let _ = drain(&mut rx);
        assert!(flow.take(&message("first console's one"), &tx).await);
        assert_eq!(drain(&mut rx), [Seen::Said(KEPT.to_string())], "by the command: {by_command}");
        assert!(matches!(login.standing(), Standing::Off { .. }));
        // Asked where there is none, `/login set` sets one.
        flow.command("/login", "set", &tx).await;
        for _ in 0..2 {
            assert!(flow.take(&message(PASS), &tx).await);
        }
        assert_eq!(login.check(PASS).await, crate::login::Checked::Right);
        let _ = drain(&mut rx);
    }
    // A change of the passphrase is a change of the login that stands: one
    // that was turned off at another console in between stays off, and the
    // idle time is the one that was set there.
    for turned_off in [true, false] {
        let (login, _root) = scratch("late-change");
        login.set(PASS, Idle::After(30)).await.unwrap();
        let flow = Flow::of(login.clone());
        flow.command("/login", "passphrase", &tx).await;
        for typed in [PASS, "another one entirely"] {
            assert!(flow.take(&message(typed), &tx).await);
        }
        if turned_off { login.turn_off().unwrap() } else { login.set_idle(Idle::After(5)).unwrap() }
        let _ = drain(&mut rx);
        assert!(flow.take(&message("another one entirely"), &tx).await);
        let told = drain(&mut rx);
        match login.standing() {
            Standing::Off { .. } => assert!(turned_off && told == [Seen::Said(KEPT.to_string())], "{told:?}"),
            Standing::Set { idle, .. } => assert!(!turned_off && idle == Idle::After(5), "{told:?}"),
            _ => panic!("{told:?}"),
        }
    }
    // A passphrase that another console changed since the current one was typed here is that one's, and is kept.
    let (login, _root) = scratch("late-other");
    login.set(PASS, Idle::After(30)).await.unwrap();
    let flow = Flow::of(login.clone());
    flow.command("/login", "passphrase", &tx).await;
    for typed in [PASS, "the one typed here"] {
        assert!(flow.take(&message(typed), &tx).await);
    }
    login.set("the other console's", Idle::After(5)).await.unwrap();
    let _ = drain(&mut rx);
    assert!(flow.take(&message("the one typed here"), &tx).await);
    assert_eq!(drain(&mut rx), [Seen::Said(KEPT.to_string())]);
    assert_eq!(login.check("the other console's").await, crate::login::Checked::Right);
    // So is one that was set while the current one typed here was being looked at, whatever it was typed for.
    for what in ["off", "passphrase"] {
        let mut set_in_it = false;
        for _ in 0..50 {
            let (login, _root) = scratch("late-current");
            login.set(PASS, Idle::After(30)).await.unwrap();
            let flow = Flow::of(login.clone());
            flow.command("/login", what, &tx).await;
            let typed = message(PASS);
            let mut taking = std::pin::pin!(flow.take(&typed, &tx));
            let there_at_once = std::future::poll_fn(|cx| std::task::Poll::Ready(taking.as_mut().poll(cx).is_ready())).await;
            if there_at_once {
                continue;
            }
            login.set("the other console's", Idle::After(5)).await.unwrap();
            let _ = drain(&mut rx);
            assert!(taking.await);
            assert_eq!(drain(&mut rx), [Seen::Said(KEPT.to_string())], "{what}");
            assert_eq!(login.check("the other console's").await, crate::login::Checked::Right, "{what}");
            set_in_it = true;
            break;
        }
        assert!(set_in_it, "the look was over at once each time");
    }
    // What stands is looked at behind the hash, which takes its time: what is settled while it is made is kept.
    let mut settled_in_it = false;
    for _ in 0..50 {
        let (login, _root) = scratch("late-hash");
        let mut setting = std::pin::pin!(login.set_over(PASS, |now| matches!(now, Standing::Unset).then_some(Idle::After(5))));
        let there_at_once = std::future::poll_fn(|cx| std::task::Poll::Ready(setting.as_mut().poll(cx).is_ready())).await;
        if !there_at_once {
            login.turn_off().unwrap();
            assert_eq!(setting.await, Ok(false));
            assert!(matches!(login.standing(), Standing::Off { .. }));
            settled_in_it = true;
            break;
        }
    }
    assert!(settled_in_it, "the hash was there at once each time");
    // So does the choice of a question asked before the record was there.
    let (login, _root) = scratch("late-choice");
    let flow = Flow::of(login.clone());
    flow.after_attach(&tx, false).await;
    login.turn_off().unwrap();
    let _ = drain(&mut rx);
    assert!(flow.take(&message(SET_ONE), &tx).await);
    assert_eq!(drain(&mut rx), [Seen::Said(KEPT.to_string())]);
    assert!(matches!(login.standing(), Standing::Off { .. }));
}

#[tokio::test]
async fn a_console_is_asked_after_its_attach_and_never_while_the_license_is_open() {
    let (login, _root) = scratch("attach");
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(64);
    flow.after_attach(&tx, true).await;
    assert!(drain(&mut rx).is_empty(), "the licence's question comes first");
    flow.after_attach(&tx, false).await;
    assert_eq!(
        drain(&mut rx),
        [Seen::Asked { secret: false, prompt: QUESTION.to_string(), options: vec![SET_ONE.to_string(), NO_LOGIN.to_string(), LATER.to_string()] }]
    );
    // Later holds nothing back, sets nothing.
    assert!(flow.take(&message(LATER), &tx).await);
    assert_eq!(login.standing(), Standing::Unset);
    let _ = drain(&mut rx);
    // Once a boot: the next attach, with no question open, is asked nothing.
    flow.after_attach(&tx, false).await;
    assert!(drain(&mut rx).is_empty());
    // A command ends an open question and goes on.
    let flow = Flow::of(login.clone());
    flow.after_attach(&tx, false).await;
    let _ = drain(&mut rx);
    assert!(!flow.take(&command("/status", ""), &tx).await, "the command goes on");
    assert_eq!(drain(&mut rx), [Seen::Ended, Seen::Said(LEFT.to_string())]);
    assert!(!flow.take(&message("hello"), &tx).await, "the next message is the operator's");
    // A record of any kind: nothing is asked. Nor without STATE.
    login.turn_off().unwrap();
    Flow::of(login.clone()).after_attach(&tx, false).await;
    Flow::nowhere().after_attach(&tx, false).await;
    assert!(drain(&mut rx).is_empty());
}

#[tokio::test]
async fn the_passphrase_is_changed_or_turned_off_only_with_the_current_one() {
    let (login, _root) = scratch("change");
    login.set(PASS, Idle::After(12)).await.unwrap();
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(64);
    // Off, with a wrong current one: nothing changes.
    flow.command("/login", "off", &tx).await;
    assert!(flow.take(&message("not the one at all"), &tx).await);
    assert_eq!(drain(&mut rx), [secret(CURRENT_PROMPT), Seen::Said(WRONG.to_string()), secret(CURRENT_PROMPT)]);
    assert!(matches!(login.standing(), Standing::Set { .. }));
    // Changed, with the right one: the new one twice, the idle time kept.
    flow.command("/login", "passphrase", &tx).await;
    assert!(flow.take(&message(PASS), &tx).await);
    assert!(flow.take(&message("another passphrase"), &tx).await);
    assert!(flow.take(&message("another passphrase"), &tx).await);
    assert_eq!(login.check("another passphrase").await, crate::login::Checked::Right);
    assert_eq!(login.check(PASS).await, crate::login::Checked::Wrong);
    assert!(matches!(login.standing(), Standing::Set { idle: Idle::After(12), .. }));
    // Off, with the right one.
    flow.command("/login", "off", &tx).await;
    assert!(flow.take(&message("another passphrase"), &tx).await);
    assert!(matches!(login.standing(), Standing::Off { .. }));
    // With none set, neither asks for one.
    let _ = drain(&mut rx);
    flow.command("/login", "passphrase", &tx).await;
    flow.command("/login", "off", &tx).await;
    assert!(drain(&mut rx).iter().all(|s| matches!(s, Seen::Said(_))), "no question");
}

#[tokio::test]
async fn lock_writes_the_stamp_only_where_a_passphrase_is_set_and_lock_after_sets_the_idle_time() {
    let (login, root) = scratch("lock");
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(64);
    let stamp = || console_login::lock_stamp(&root.join("run/console-lock"));
    flow.command("/lock", "", &tx).await;
    assert!(stamp().is_none(), "nothing to lock with");
    assert!(matches!(&drain(&mut rx)[..], [Seen::Said(t)] if t.contains("/login set")));
    login.set(PASS, Idle::After(30)).await.unwrap();
    flow.command("/lock", "", &tx).await;
    let first = stamp().expect("a lock stamp");
    flow.command("/lock", "", &tx).await;
    assert_ne!(stamp().unwrap(), first, "each lock a new stamp");
    flow.command("/lock", "after 5", &tx).await;
    assert!(matches!(login.standing(), Standing::Set { idle: Idle::After(5), .. }));
    flow.command("/lock", "after never", &tx).await;
    assert!(flow.take(&message(PASS), &tx).await, "a longer time asks for the passphrase");
    assert!(matches!(login.standing(), Standing::Set { idle: Idle::Never, .. }));
    let _ = drain(&mut rx);
    for bad in ["after 0", "after", "after -3", "after soon", "now please"] {
        flow.command("/lock", bad, &tx).await;
        assert!(matches!(&drain(&mut rx)[..], [Seen::Said(t)] if t.starts_with("Usage:")), "{bad}");
    }
    assert!(matches!(login.standing(), Standing::Set { idle: Idle::Never, .. }), "nothing changed");
    flow.command("/login", "set now", &tx).await;
    assert!(matches!(&drain(&mut rx)[..], [Seen::Said(t)] if t.starts_with("Usage:")), "a passphrase is never an argument");
}

/// Who sits at a console that is open may shorten the time after which it
/// locks. A longer time, or never, leaves the console open for the next
/// one who comes by, so it is asked for as a change of the passphrase is.
#[tokio::test]
async fn a_longer_idle_time_asks_for_the_passphrase_and_a_shorter_one_does_not() {
    let (login, _root) = scratch("longer");
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(64);
    login.set(PASS, Idle::After(30)).await.unwrap();
    for (args, before, wanted) in [("after 31", 30, Idle::After(31)), ("after never", 31, Idle::Never)] {
        // A wrong one changes nothing.
        flow.command("/lock", args, &tx).await;
        assert_eq!(drain(&mut rx), [secret(CURRENT_PROMPT)], "{args}");
        assert!(flow.take(&message("not the one"), &tx).await);
        // It is asked for again, under a mask: a second try is no message.
        assert_eq!(drain(&mut rx), [Seen::Said(WRONG.to_string()), secret(CURRENT_PROMPT)]);
        assert_eq!(login.standing().idle(), Some(Idle::After(before)), "{args}");
        // The right one does.
        assert!(flow.take(&message(PASS), &tx).await);
        assert_eq!(drain(&mut rx), [Seen::Said(format!("The consoles lock {}.", idle_words(wanted)))]);
        assert_eq!(login.standing().idle(), Some(wanted));
    }
    // From never any number of minutes is shorter, and so is the same again.
    for minutes in [600, 600, 5] {
        flow.command("/lock", &format!("after {minutes}"), &tx).await;
        assert_eq!(drain(&mut rx), [Seen::Said(format!("The consoles lock {}.", idle_words(Idle::After(minutes))))]);
        assert_eq!(login.standing().idle(), Some(Idle::After(minutes)));
    }
}

#[tokio::test]
async fn no_reply_shows_a_passphrase_or_the_hash() {
    let (login, _root) = scratch("quiet");
    let flow = Flow::of(login.clone());
    let (tx, mut rx) = mpsc::channel(256);
    flow.after_attach(&tx, false).await;
    for text in [SET_ONE, PASS, PASS] {
        flow.take(&message(text), &tx).await;
    }
    flow.command("/login", "", &tx).await;
    flow.command("/lock", "after 7", &tx).await;
    flow.command("/login", "passphrase", &tx).await;
    for text in [PASS, "second passphrase", "second passphrase"] {
        flow.take(&message(text), &tx).await;
    }
    flow.command("/login", "off", &tx).await;
    flow.take(&message("second passphrase"), &tx).await;
    let Standing::Off { .. } = login.standing() else { panic!("off at the end") };
    let seen = format!("{:?}", drain(&mut rx));
    for secret in [PASS, "second passphrase", "$argon2"] {
        assert!(!seen.contains(secret), "{secret} in {seen}");
    }
    // The status's sentence says what is set, never the hash.
    login.set(PASS, Idle::After(30)).await.unwrap();
    let said = crate::login::summary(&login.standing());
    assert!(said.contains("a console passphrase is set") && !said.contains("$argon2") && !said.contains(PASS), "{said}");
}

/// A trigger's turn and the turn `/continue` hands over go to
/// `handle_request` as the brain's own: the question takes only what a
/// console sent, in `console_request` and in the door before a session.
#[test]
fn a_trigger_turn_is_never_taken_for_a_passphrase() {
    let service = include_str!("../mod.rs");
    assert_eq!(service.matches(".login.take(").count(), 1, "one place in the operational loop");
    let start = service.find("async fn console_request(").expect("console_request");
    let end = start + service[start..].find("\n}\n").expect("its end");
    assert!(service[start..end].contains("ctx.login.take(&req, tx)"), "the question is asked of a console's request");
    let door = include_str!("../update.rs");
    assert_eq!(door.matches("self.login.take(").count(), 1, "and of the door's frames before a session");
    // Nothing else in the service reads the question.
    for file in [include_str!("../turn.rs"), include_str!("../attach.rs"), include_str!("../slash.rs"), include_str!("../learning_loop.rs")] {
        assert!(!file.contains(".login.take("), "a second reader of the question");
    }
}
