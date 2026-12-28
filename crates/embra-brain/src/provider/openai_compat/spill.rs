//! Whether a reply's visible text is the rest of its reasoning.
//!
//! A model server hands a reply over in two parts, the reasoning and the
//! visible text, and the reasoning ends at the first tag that closes it,
//! whoever wrote the tag and why. A model that writes the tag out inside
//! its reasoning (it quotes a message that holds one, or it thinks about
//! chat formats) is cut off there, and the rest of what it thinks arrives
//! as its reply: shown to the operator, kept in the session, sent to the
//! other members of an epoch. It happens on a server that finds the tag by
//! reading the text, whatever the model, and on one that matches the
//! model's own token with a model that writes the tag as that token. A
//! server may end a reasoning at another of the model's tokens as well: a
//! native model's server ends a Qwen model's at the token that opens a
//! tool call, and the visible text then begins with the tag that opens a
//! call. The brain cannot see which it speaks to, and asks every reply of
//! an OpenAI-compatible server the same question.
//!
//! The question is asked of the cut alone: how the reasoning stops and how
//! the visible text begins. A reply that is one begins a sentence; the
//! rest of a thought begins in the middle of one, and leaves open what the
//! reasoning had opened. No model is named and no server: the signs are of
//! the text.
//!
//! - the visible text begins in the middle of a sentence: with closing
//!   punctuation, a line's end spelt out as a quoted message holds it, or a
//!   quotation mark that closes. A quotation or a code span that the text
//!   closes again on its first line is its own, and no sign, unless the
//!   reasoning's last line left such a mark open; nor is a path, a file's
//!   name or a formula, which begin with such characters;
//! - it begins with control markup of a chat format (`chat_markup`), and
//!   the reasoning stopped inside a sentence (`stops_inside_a_sentence`):
//!   the markup is the next word of the thought;
//! - the reasoning ends on a quotation mark that opens, and the visible
//!   text begins with the one that closes it: a quoted tag was cut out;
//! - the end of the reasoning opens a reasoning tag that nothing closes.
//!   One that stands inside a quotation or a code span which its line
//!   closes is a tag the reasoning speaks of;
//! - the reasoning stops inside a sentence and the visible text goes on in
//!   lower case;
//! - the reasoning stops inside a code span its last line opened, or
//!   inside a code block, and the visible text closes it: a model that
//!   sketches a chat template writes the tags inside one;
//! - the visible text begins with such markup after a reasoning that ended
//!   its sentence.
//!
//! The last four are weak signs: a short reply in lower case after a
//! reasoning that ended without a full stop shows one too, so does a
//! reply after a reasoning whose last line was written carelessly, and a
//! reply that sketches a chat format, as an operator may ask for one,
//! begins with markup. Alone they decide only at the reply's end
//! ([`weak`], [`rest_of_the_reasoning`]). A text that goes on in lower
//! case, or closes what the reasoning left open, is the rest of the
//! reasoning where it holds a tag a reasoning is framed with, as the rest
//! of a reasoning that was cut at one does. A text that goes on in lower
//! case, or begins with markup, is the rest of the reasoning where the
//! reply goes on to call a tool, and a wrong guess costs a line of
//! narration. In a reply that ends the turn, a text that begins with
//! markup after a reasoning that ended its sentence is the reply, though
//! it holds such a tag: the sketch of a chat format names them.
//!
//! White space at the cut says nothing (a server may drop it, and another
//! may leave a line's end before every reply), and what the reasoning
//! quoted long before the cut is no sign: it is read at its end, and for
//! what is still open there. How often each sign is right and wrong on
//! replies that were kept is counted by the ignored test below, over a
//! file of cuts.

use crate::chat_markup;

/// How much of the reasoning's end is read, in characters.
const WINDOW: usize = 200;

/// How much visible text is waited for before the cut is read, in
/// characters past its white space: a quotation mark, a full stop and what
/// follows it.
const ENOUGH: usize = 3;

/// The same for a text that begins with `<`, a tag with its value, and for
/// one that begins with a mark that may close a quotation: whether the
/// text closes it again says whose it is.
const ENOUGH_FOR_A_TAG: usize = 48;

/// The same for a text that begins with a mark that may close and with
/// what follows one that does, while its first line has not closed it
/// again: a command in back ticks is longer than a tag.
const ENOUGH_FOR_A_LINE: usize = 200;

/// What the cut shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sign {
    MidSentence,
    /// The text begins with markup and the reasoning stopped inside a
    /// sentence.
    MarkupMidSentence,
    QuoteCutInTwo,
    TagLeftOpen,
    GoesOnInLowerCase,
    CodeSpanLeftOpen,
    CodeBlockLeftOpen,
    /// The text begins with markup and the reasoning had ended its
    /// sentence.
    BeginsWithMarkup,
}

impl Sign {
    fn is_weak(self) -> bool {
        matches!(self, Sign::GoesOnInLowerCase | Sign::CodeSpanLeftOpen | Sign::CodeBlockLeftOpen | Sign::BeginsWithMarkup)
    }
}

/// Whether the signs are too weak to decide by themselves: weak ones with
/// no other beside them.
pub(super) fn weak(signs: &[Sign]) -> bool {
    !signs.is_empty() && signs.iter().all(|sign| sign.is_weak())
}

/// Whether a visible text that showed weak signs alone is the rest of the
/// reasoning, asked once the reply has ended and `visible` is all of it.
/// A text that holds a tag a reasoning is framed with is, when it goes on
/// in lower case or closes the code span or block the reasoning left
/// open: the rest of a reasoning that was cut at such a tag names it
/// again. Without one, only a text that goes on in lower case in a reply
/// that calls a tool is: a careless last line of reasoning before a
/// step's narration leaves a code span open too, and five of 3,886 kept
/// steps did. A text that begins with markup after a reasoning that ended
/// its sentence is the rest of the reasoning in a reply that calls a tool,
/// and in no other: a reply that sketches a chat format begins with markup
/// and names such a tag, and two replies of a native model that did were
/// taken, with their turns, while markup alone decided.
pub(super) fn rest_of_the_reasoning(signs: &[Sign], visible: &str, calls_a_tool: bool) -> bool {
    let visible = visible.trim_start();
    let goes_on = signs.contains(&Sign::GoesOnInLowerCase);
    let markup = signs.contains(&Sign::BeginsWithMarkup);
    let closes = signs.iter().any(|sign| match sign {
        Sign::CodeSpanLeftOpen => visible.lines().next().is_some_and(|line| line.contains('`')),
        Sign::CodeBlockLeftOpen => visible.lines().any(fences),
        Sign::GoesOnInLowerCase | Sign::BeginsWithMarkup | Sign::MidSentence | Sign::MarkupMidSentence | Sign::QuoteCutInTwo | Sign::TagLeftOpen => false,
    });
    ((goes_on || markup) && calls_a_tool) || ((goes_on || closes) && chat_markup::holds_reasoning_tag(visible))
}

/// A line that opens or closes a code block.
fn fences(line: &str) -> bool {
    line.trim_start().starts_with("```")
}

/// The tag a reasoning opens with where a template writes it as text.
const OPENS: &str = "<think>";
const CLOSES: &str = "</think>";

/// Punctuation that closes and begins no sentence, in the scripts'
/// own forms: a comma, a full stop, a bracket that closes, a quotation
/// mark that only ever closes. The angle marks are none: German and Danish
/// print them the other way round, and Swedish and Finnish write one for
/// both ends.
fn closes(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | ';' | ':' | '?' | ')' | ']' | '}' | '…'
            | '。' | '、' | '，' | '；' | '：' | '？' | '）' | '］' | '｝' | '」' | '』' | '】' | '》' | '〉'
            | '،' | '؛' | '؟' | '।' | '॥'
    )
}

/// A quotation mark that may close.
fn closing_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '`' | '’' | '”' | '»' | '›')
}

/// The mark that closes what `c` opens.
fn partner(c: char) -> &'static [char] {
    match c {
        '`' => &['`'],
        '"' => &['"'],
        '\'' => &['\''],
        '“' => &['”'],
        '‘' => &['’'],
        '„' => &['“', '”'],
        '‚' => &['‘', '’'],
        '«' => &['»'],
        '‹' => &['›'],
        '「' => &['」'],
        '『' => &['』'],
        '《' => &['》'],
        '〈' => &['〉'],
        _ => &[],
    }
}

/// The marks that close what `c` opens where it opens a quotation or a code
/// span, one that closes others too. In angle marks a German one ends on
/// the other mark, and a Swedish one on the same.
fn ends_of(c: char) -> &'static [char] {
    match c {
        '»' => &['«', '»'],
        '›' => &['‹', '›'],
        '”' => &['”'],
        '’' => &['’'],
        _ => partner(c),
    }
}

/// What a sentence, a quotation or a line of a list can end on, a
/// quotation mark where it closes ([`ends_on_a_mark_that_opens`]).
fn ends_a_sentence(c: char) -> bool {
    (closes(c) && !matches!(c, ',' | '、' | '，' | '،')) || matches!(c, '!' | '！' | '"' | '\'' | '`' | '’' | '‘' | '”' | '“' | '»' | '«' | '›' | '‹' | '*' | '>')
}

/// Whether the reasoning ends where a sentence, a quotation or a line of a
/// list can end: after it a text that begins in lower case is no sign.
fn stands_at_an_end(all: &str) -> bool {
    all.chars().next_back().is_none_or(ends_a_sentence) && !ends_on_a_mark_that_opens(all)
}

/// Whether the reasoning stopped inside a sentence: on a character that
/// ends none (a word, a figure, a comma), on a colon, which announces what
/// the visible text then begins with, or on a quotation mark that opens. A
/// reasoning the model ended itself ends its sentence: of 4,742 replies
/// that were kept, 13 came after one that stopped so, and none after a
/// colon.
fn stops_inside_a_sentence(all: &str) -> bool {
    all.ends_with([':', '：']) || !stands_at_an_end(all)
}

/// Whether a mark that opens or closes opens, by what stands before it:
/// white space, a bracket that opens, or nothing.
fn opens_behind(before: Option<char>) -> bool {
    before.is_none_or(|before| before.is_whitespace() || matches!(before, '(' | '[' | '{'))
}

/// Whether a mark right behind `before` closes, by its place: behind a
/// letter of a script that has capitals, a figure from 0 to 9, or the stop
/// or the bracket that ends a sentence.
fn closes_behind(before: Option<char>) -> bool {
    before.is_some_and(|c| c.is_ascii_alphanumeric() || c.is_lowercase() || c.is_uppercase() || matches!(c, '.' | '!' | '?' | '…' | ')' | ']' | '}'))
}

/// How many back ticks fence a code block; one or two are a code span's.
const FENCE: usize = 3;

/// The runs of back ticks in `text`, by their lengths, as they stand.
fn runs(text: &str) -> impl Iterator<Item = usize> {
    text.split(|c| c != '`').map(str::len).filter(|length| *length > 0)
}

/// How many code fences `text` holds, wherever they stand.
fn count_fences(text: &str) -> usize {
    runs(text).filter(|length| *length >= FENCE).count()
}

fn last_line(all: &str) -> &str {
    all.lines().next_back().unwrap_or_default()
}

/// Whether what `visible` begins with can close the run of `mark` that
/// `all` ends on, by its length, a fence's counted as three: what one back
/// tick opened, one closes. A fence with a word right behind it closes
/// none: it opens a block of its own. Where the text begins with another
/// mark there is no length to compare.
fn as_long_as(visible: &str, all: &str, mark: char) -> bool {
    let length = |run: &mut dyn Iterator<Item = char>| run.take_while(|c| *c == mark).count().min(FENCE);
    let own = length(&mut visible.chars());
    let opens = own == FENCE && visible.trim_start_matches(mark).starts_with(word);
    own == 0 || (!opens && own == length(&mut all.chars().rev()))
}

/// Whether the mark `all` ends on opens a quotation, a code span or a code
/// block. One that closes what stands before it is the end of a quotation
/// and no half of one, and what begins with the same mark behind it is a
/// text of its own. A quotation mark and a back tick do either: one opens
/// when it is left over on its line and does not stand where one that
/// closes does. An apostrophe is the same mark as a single quotation mark,
/// so that one is not counted and goes by its place. The mark that closes a
/// French quotation opens a German one: it does behind white space, where
/// no quotation it could close is open. In doubt the mark closes: a reply
/// that is taken for reasoning is lost.
fn ends_on_a_mark_that_opens(all: &str) -> bool {
    let Some(mark) = all.chars().next_back() else { return false };
    let before = all.trim_end_matches(mark);
    if closes_behind(before.chars().next_back()) {
        return false;
    }
    let run = all[before.len()..].chars().count();
    match mark {
        '`' if run >= FENCE => ends_on_a_fence_that_opens(all, before),
        '`' => leaves_a_span_open(last_line(all)) == Some(run),
        '"' => last_line(all).matches(mark).count() % 2 == 1,
        '\'' => opens_behind(before.chars().next_back()),
        '»' | '›' => opens_behind(before.chars().next_back()) && before.matches(ends_of(mark)[0]).count() == before.matches(mark).count(),
        _ => !partner(mark).is_empty(),
    }
}

/// The same for a code fence, with what stands `before` it. On a line of
/// its own it opened the block that is open after it. Behind other text it
/// is a fence the reasoning speaks of, or the end of a block: it opens when
/// no block was open and it is left over, on its line and in all.
fn ends_on_a_fence_that_opens(all: &str, before: &str) -> bool {
    if before.rsplit('\n').next().is_none_or(|line| line.trim().is_empty()) {
        return leaves_a_block_open(all);
    }
    all.lines().filter(|line| fences(line)).count() % 2 == 0 && count_fences(all) % 2 == 1 && count_fences(last_line(all)) % 2 == 1
}

/// Whether `all` opened a code block and did not close it: the lines that
/// begin with a fence are odd in number, and so are its fences. A model
/// also writes a block on one line, opens one behind a colon and closes one
/// behind its last word: where one of the two counts is even, the block is
/// taken for closed.
fn leaves_a_block_open(all: &str) -> bool {
    all.lines().filter(|line| fences(line)).count() % 2 == 1 && count_fences(all) % 2 == 1
}

/// The back ticks that opened a code span on `line` which the line does not
/// close, by their number. A run closes what a run of its own length
/// opened, and is the span's own text in any other.
fn leaves_a_span_open(line: &str) -> Option<usize> {
    runs(line).filter(|length| *length < FENCE).fold(None, |open, run| match open {
        None => Some(run),
        Some(opened) => (opened != run).then_some(opened),
    })
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A quotation mark or the back ticks of a code span, with how many of
/// them stand together (a quotation mark counts one).
type Mark = (char, usize);

/// The marks of `text`, each with what stands before it and behind it. A
/// code fence is none.
fn marks(text: &str) -> impl Iterator<Item = (Option<char>, Mark, Option<char>)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        while let Some(c) = text[at..].chars().next() {
            let before = text[..at].chars().next_back();
            let ticks = text[at..].len() - text[at..].trim_start_matches('`').len();
            at += ticks.max(c.len_utf8());
            if ticks < FENCE && (!partner(c).is_empty() || closing_quote(c)) {
                return Some((before, (c, ticks.max(1)), text[at..].chars().next()));
            }
        }
        None
    })
}

/// Whether the mark `(before, mark, behind)` closes what `opened` opened. A
/// code span closes on as many back ticks as opened it, and an apostrophe
/// inside a word closes nothing.
fn closes_the(opened: Mark, (before, mark, behind): (Option<char>, Mark, Option<char>)) -> bool {
    ends_of(opened.0).contains(&mark.0) && opened.1 == mark.1 && !(matches!(mark.0, '\'' | '’') && before.is_some_and(word) && behind.is_some_and(word))
}

/// The marks `line` opens and does not close, in their order. What stands
/// in a code span is the span's own text. A mark that closes nothing the
/// line opened, and stands where one that closes does, ends a quotation of
/// an earlier line.
fn left_open(line: &str) -> Vec<Mark> {
    let mut open: Vec<Mark> = Vec::new();
    for (before, mark, behind) in marks(line) {
        let closes = open.iter().rposition(|opened| closes_the(*opened, (before, mark, behind)));
        if open.last().is_some_and(|(c, _)| *c == '`') && closes != Some(open.len() - 1) {
            continue;
        }
        match (closes, mark.0) {
            (Some(at), _) => open.truncate(at),
            (None, '`') => open.push(mark),
            (None, '"' | '“' | '‘' | '«' | '‹') if !closes_behind(before) => open.push(mark),
            (None, '\'' | '’' | '”' | '»' | '›') if opens_behind(before) && !behind.is_some_and(char::is_whitespace) => open.push(mark),
            (None, '"' | '“' | '‘' | '«' | '‹' | '\'' | '’' | '”' | '»' | '›') => {}
            (None, _) => open.push(mark),
        }
    }
    open
}

/// Whether `text` closes what `opened` opened before it. A mark that stands
/// where one that opens does, with white space or a bracket before it and a
/// word behind it, opens another, which the next one closes; one at the
/// text's very start closes.
fn is_closed_in(text: &str, opened: Mark) -> bool {
    let mut another = false;
    for (before, mark, behind) in marks(text) {
        if !closes_the(opened, (before, mark, behind)) {
            continue;
        }
        match another {
            true => another = false,
            false if before.is_some() && opens_behind(before) && behind.is_some_and(word) => another = true,
            false => return true,
        }
    }
    false
}

/// Whether the mark `visible` begins with opens a quotation or a code span
/// of the text's own: the next such mark on the line closes it. Between
/// the two stands no word (`},`, a space), or the second stands where one
/// that closes does, with no word behind it and, unless the reasoning
/// ended its sentence, no white space before it. One that closes what
/// another mark between the two opened is not the text's first one's.
fn opens_its_own(visible: &str, after_a_sentence: bool) -> bool {
    let mut line = visible.lines().next().unwrap_or_default().chars();
    let Some(mark) = line.next() else { return false };
    let rest = line.as_str();
    let Some(at) = rest.find(ends_of(mark)) else { return false };
    let (between, behind) = rest.split_at(at);
    let mut behind = behind.chars();
    let last = behind.next();
    let white = |c: char| c.is_whitespace();
    let tight = after_a_sentence || (!between.starts_with(white) && !between.ends_with(white));
    let anothers = left_open(between).iter().any(|(opened, _)| last.is_some_and(|last| ends_of(*opened).contains(&last)));
    !anothers && (!between.contains(word) || (tight && behind.next().is_none_or(|c| !word(c))))
}

/// Whether the mark `visible` begins with may still turn out to open a
/// quotation or a code span of its own: it is on its first line, which has
/// not closed it.
fn may_open_its_own(visible: &str) -> bool {
    let mut chars = visible.chars();
    chars.next().is_some_and(|mark| closing_quote(mark) && !chars.as_str().contains('\n') && !chars.as_str().contains(ends_of(mark)))
}

/// Whether the reasoning's last line left open what `visible` begins by
/// closing: the quotation or the code span of its first mark. A mark that
/// opens one in another script closes where no word stands behind it.
fn was_left_open(all: &str, visible: &str) -> bool {
    let Some((None, first, behind)) = marks(visible).next() else { return false };
    let opens_a_word = !partner(first.0).is_empty() && !closing_quote(first.0) && behind.is_some_and(word);
    !opens_a_word && left_open(last_line(all)).into_iter().any(|opened| closes_the(opened, (None, first, behind)))
}

/// Whether the reasoning's last line left bold open and `visible` begins by
/// closing it, behind a sentence's stop or before one.
fn closes_bold(all: &str, visible: &str) -> bool {
    let stop = |c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?');
    let closed = visible.strip_prefix(stop).unwrap_or(visible).strip_prefix("**");
    closed.is_some_and(|rest| rest.chars().next().is_none_or(|c| c.is_whitespace() || stop(c))) && last_line(all).matches("**").count() % 2 == 1
}

/// Whether the visible text begins in the middle of a sentence, by its
/// first three characters. In doubt it does not: a path begins with a full
/// stop (`./run.sh`), a code span with any mark (`:wq`, `}`), a formula
/// with a backslash (`\boxed`), and a reply that is taken for reasoning is
/// lost.
fn mid_sentence(visible: &str) -> bool {
    let mut chars = visible.chars();
    let Some(first) = chars.next() else { return false };
    let second = chars.next();
    let third = chars.next();
    match first {
        // A line's end, a tab or a quotation mark, spelt out as a quoted
        // message holds it. A small letter more is a formula's word
        // (`\nabla`).
        '\\' => match second {
            None => true,
            Some('n' | 'r' | 't') => third.is_none_or(|c| !c.is_lowercase()),
            Some(c) => closing_quote(c),
        },
        // A stop before anything else is a name's or a path's own, and a
        // colon or a semicolon a face's.
        '.' => second.is_none_or(|c| c.is_whitespace() || closing_quote(c) || matches!(c, ')' | ']' | '}')),
        ':' | ';' => second.is_none_or(char::is_whitespace),
        c if closes(c) => true,
        c if closing_quote(c) => match (second, third) {
            (None | Some('—' | '–'), _) => true,
            (Some(c), _) if c.is_whitespace() => true,
            (Some(')' | ']' | '}'), Some('.' | ',')) | (Some('.'), Some(')')) => true,
            (Some('.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'), after) => after.is_none_or(char::is_whitespace),
            // Points before a word are a quotation's that begins inside a
            // sentence. The other scripts' stops stand without a space
            // behind them.
            (Some(c), after) => closes(c) && c != '…' && after != Some(first),
        },
        _ => false,
    }
}

/// Whether `visible` begins with points that leave something out: a reply
/// can. After a reasoning that stopped inside a sentence its sentence goes
/// on there. Two before a stroke are a path's.
fn begins_with_points(visible: &str) -> bool {
    visible.starts_with('…') || (visible.starts_with("..") && !visible.starts_with("../"))
}

/// Whether the tag at `at` in `all` is quoted whole: a quotation or a code
/// span its line opened before it is closed behind it on that line. The
/// reasoning speaks of the tag there, and opens nothing with it.
fn is_quoted_whole(all: &str, at: usize) -> bool {
    let before = all[..at].rsplit('\n').next().unwrap_or_default();
    let after = all[at + OPENS.len()..].lines().next().unwrap_or_default();
    left_open(before).into_iter().any(|opened| is_closed_in(after, opened))
}

/// The last `WINDOW` characters of `text`.
fn end_of(text: &str) -> &str {
    match text.char_indices().rev().nth(WINDOW - 1) {
        Some((at, _)) => &text[at..],
        None => text,
    }
}

/// What the cut between `reasoning` and `visible` shows. `whole`: the
/// reply has ended, and `visible` is all of its visible text. `None`: not
/// enough of the visible text has arrived to read the cut.
pub(super) fn read(reasoning: &str, visible: &str, whole: bool) -> Option<Vec<Sign>> {
    let visible = visible.trim_start();
    let enough = if visible.starts_with(|c| c == '<' || closing_quote(c)) { ENOUGH_FOR_A_TAG } else { ENOUGH };
    if !whole && visible.chars().nth(enough - 1).is_none() {
        return None;
    }
    let mut signs = Vec::new();
    let Some(first) = visible.chars().next() else { return Some(signs) };
    let all = reasoning.trim();
    let end = end_of(all);
    let inside = stops_inside_a_sentence(all);
    let closes_one = was_left_open(all, visible);
    let mid = if begins_with_points(visible) { inside } else { mid_sentence(visible) || (closes_one && !closing_quote(first)) };
    if mid && !closes_one {
        if !whole && may_open_its_own(visible) && visible.chars().nth(ENOUGH_FOR_A_LINE - 1).is_none() {
            return None;
        }
        if !opens_its_own(visible, !inside) {
            signs.push(Sign::MidSentence);
        }
    } else if mid || closes_bold(all, visible) {
        signs.push(Sign::MidSentence);
    }
    let markup = chat_markup::at(visible).is_some();
    if markup && inside {
        signs.push(Sign::MarkupMidSentence);
    }
    let last = end.chars().next_back();
    if last.is_some_and(|last| ends_of(last).contains(&first) && as_long_as(visible, all, last)) && ends_on_a_mark_that_opens(all) {
        signs.push(Sign::QuoteCutInTwo);
    }
    // A tag a server left at the reasoning's very start opened the
    // reasoning itself, and is not one the model wrote out.
    if let Some(at) = end.rfind(OPENS).map(|at| all.len() - end.len() + at)
        && !all[at..].contains(CLOSES)
        && at > 0
        && !is_quoted_whole(all, at)
    {
        signs.push(Sign::TagLeftOpen);
    }
    if first.is_lowercase() && !stands_at_an_end(all) {
        signs.push(Sign::GoesOnInLowerCase);
    }
    // What the reasoning opened and did not close: a code block, by the
    // lines that open and close one over all of it and by its fences, or
    // else a code span on its last line, by that line's back ticks.
    if leaves_a_block_open(all) {
        signs.push(Sign::CodeBlockLeftOpen);
    } else if leaves_a_span_open(last_line(all)).is_some() {
        signs.push(Sign::CodeSpanLeftOpen);
    }
    if markup && !signs.contains(&Sign::MarkupMidSentence) {
        signs.push(Sign::BeginsWithMarkup);
    }
    Some(signs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signs(reasoning: &str, visible: &str) -> Vec<Sign> {
        read(reasoning, visible, true).unwrap()
    }

    /// A reply that begins a sentence after a reasoning that ended one
    /// shows no sign, whatever white space the server left at the cut. A
    /// code span may begin with a stop, a bracket or a hyphen of its own, a
    /// formula with a backslash, a quotation with an angle mark, and a
    /// path with a full stop (a review of 2026-12-27).
    #[test]
    fn a_reply_that_begins_a_sentence_shows_no_sign() {
        let reasoning = "The user asks for the limit. I read the file; it is 37.";
        for visible in [
            "The limit is 37.",
            "\n\nThe limit is 37.",
            "37",
            "`limits.rs` sets it to 37.",
            "\"Harbor\" is the project's name.",
            ".env holds it.",
            ":) it is 37",
            "- 37\n- 90",
            "**37**",
            "(37, as the file says)",
            "{\"limit\": 37}",
            "`--limit 37` sets it.",
            "`-l` sets it.",
            "`:wq` saves the file and quits.",
            "`!important` wins.",
            "`?` stands for one character.",
            "`.` is the directory itself.",
            "`..` is the directory above it.",
            "`...` stands for the rest.",
            "`}` is missing on line 12.",
            "`);` is missing on line 12.",
            "\",\" parts the values.",
            "`…` stands for the rest.",
            "`…/src/main.rs` holds the entry point.",
            "\"…and so on\" is how the file ends.",
            "\"… and so on\" is how the file ends.",
            "`},` is missing on line 12.",
            "`. ./env.sh` loads the variables.",
            "`, ` separates the values.",
            "`—` is the em dash.",
            "` ` is one space.",
            "\", \" separates the values.",
            "\"。\" ends a sentence there.",
            "'.' is the directory itself.",
            "’, ’ skiljer värdena åt.",
            "»…« steht für den Rest.",
            "./scripts/run.sh starts it.",
            "../README.md says so.",
            "... and that is all of it.",
            "…and that is all of it.",
            ".* matches every name.",
            "\\(x = 37\\)",
            "\\[ x = 37 \\]",
            "\\boxed{37}",
            "\\nabla f is zero there.",
            "\\theta is 37 degrees.",
            "¿Cuál? 37.",
            "»Hafen« ist der Name des Projekts.",
            "»Hamnen» är projektets namn.",
            "`. .venv/bin/activate && pip install -r requirements.txt` sets it up.",
            "` AND ` joins the two filters.",
            "\", and \" joins the last two names.",
            "限度は37です。",
            "ok, 37.",
        ] {
            assert_eq!(signs(reasoning, visible), [], "{visible:?}");
        }
        assert_eq!(signs("", "anything, even this"), [], "a reply without reasoning has no cut");
        // A careless last line, without a full stop, is no cut where the reply names a path.
        assert_eq!(signs("Let me name the file", "../README.md says so."), []);
    }

    /// The rest of a thought begins in the middle of a sentence: closing
    /// punctuation, a line's end, a tab or a quotation mark spelt out, a
    /// quotation mark that closes, in any script, and behind any white
    /// space.
    #[test]
    fn a_text_that_begins_mid_sentence_is_the_rest_of_the_reasoning() {
        let reasoning = "The message ends with the tag";
        for visible in [
            ". Then the call begins again.",
            "\n\n, which closes the block.",
            ") and after it the call.",
            "` is what the template writes.",
            "\" is the last line.",
            "”, and nothing follows.",
            "\\n\\n and then the call",
            "'. So the sender's call went wrong.",
            "`.",
            "\"",
            "。それから",
            "」と書いてある",
            "… and so on",
            ": so it was never closed",
            "`). Then the call begins.",
            "`), which closes the block.",
            "`.) And after it the call.",
            "`: the block ends there.",
            "`—and nothing follows.",
            "`，然后是调用",
            "\\nNow the call",
            "\\t and then the call",
            "\\\" and then the call",
            // What another quotation on the line opens and closes is no end of the mark in front.
            "` is what `limits.rs` writes.",
            "\", says the \"sender\".",
            "' is what the senders' messages hold.",
            "`, then `limits.rs` and the rest.",
        ] {
            assert!(signs(reasoning, visible).contains(&Sign::MidSentence), "{visible:?}");
        }
        // The mark in front closes what the reasoning's last line left open, though one behind it could close it.
        for (reasoning, visible) in [
            ("The two are `a and", "`, `limits.rs` and the rest."),
            ("The two are \"a and", "\", \"b\" and the rest."),
            ("The message ends with “the tag", "”, and “then” the call begins."),
            ("The message ends with 'the tag", "', and the senders' messages hold it."),
            ("The message doesn't say 'the tag", "', and the senders' messages hold it."),
            ("Die Nachricht endet mit „das Zeichen", "“, und „dann“ beginnt der Aufruf."),
            ("**It ends with the tag", ".** Then the call begins."),
            ("**It ends with the tag", "**, and the call begins."),
            // After a sentence that ended, the mark still closes what the line left open.
            ("He wrote “The tag is here. It ends.", "”, and “then” the call begins."),
        ] {
            assert!(signs(reasoning, visible).contains(&Sign::MidSentence), "{reasoning:?} {visible:?}");
        }
        assert!(signs("The limit is **37**.", "**, and the call begins.").is_empty(), "nothing was left open in bold");
    }

    /// Texts that begin with markup of a chat format, spelt apart or not.
    const MARKUP: [&str; 5] = ["<tool_call>\n<function=swarm_send>", "\n\n< tool_call>\n< function=swarm_send>", "</think>\n\nNow the answer", "<|im_end|>", "<｜end▁of▁sentence｜>"];

    /// A visible text that begins with markup of a chat format is the rest
    /// of the reasoning where the reasoning stopped inside a sentence: on
    /// a word, a comma, a colon, the figure of a line it was quoting, or a
    /// quotation mark that opens. The markup is the thought's next word.
    #[test]
    fn a_text_that_begins_with_chat_markup_after_a_reasoning_that_stopped_inside_a_sentence_is_its_rest() {
        for reasoning in [
            "The message ends with",
            "The template has special tokens for reasoning:",
            "Its trace:\n  - meta b3: started 09:12:20, elapsed_ms=1",
            "The marks it uses are these,",
            "The last lines are maybe \"",
            "The last lines are maybe '",
            "The block ends with (`",
            "It says “",
            "It says 「",
            "予定は：",
            "Die Nachricht beginnt mit »",
            "»Hafen« ist der Name, und sie beginnt mit »",
            "Sie beginnt mit ›",
        ] {
            for visible in MARKUP {
                let found = signs(reasoning, visible);
                assert!(found.contains(&Sign::MarkupMidSentence) && !found.contains(&Sign::BeginsWithMarkup) && !weak(&found), "{reasoning:?} {visible:?} {found:?}");
            }
            assert!(!signs(reasoning, "<details>\nA normal reply.").contains(&Sign::MarkupMidSentence), "a tag of another name is no markup");
        }
        assert_eq!(signs("The message ends with", "<tool_call> and after it the call"), [Sign::MarkupMidSentence]);
    }

    /// After a reasoning that ended its sentence, a text that begins with
    /// markup shows a weak sign and no other: a reply that sketches a chat
    /// format, as an operator may ask for one, begins so, and names the
    /// tags a reasoning is framed with. It is the rest of the reasoning in
    /// a reply that goes on to call a tool, and the reply where it ends
    /// the turn. Two replies of a native model that began with a marker
    /// were taken, with their turns, while markup alone decided.
    #[test]
    fn a_text_that_begins_with_chat_markup_after_a_reasoning_that_ended_its_sentence_shows_a_weak_sign() {
        let sketch = "<|thinking|>\nThe harbor is quiet today.\n</thinking>\nYes, it is.\n\nANSWER: the second marker ends the thinking.";
        for reasoning in [
            "Now let me write the reply.",
            "That is the whole plan!",
            "Is that all? Yes, and I can answer?",
            "I will quote it (as asked)",
            "The file says \"done\"",
            "The file says ‘done’",
            "Le fichier dit « fait »",
            "Die Datei sagt »fertig«",
            "Die Datei sagt ›fertig‹",
            "Die Datei sagt „fertig“",
            "Die Datei sagt ‚fertig‘",
            "Le fichier dit « c'est\nfait »",
            "The label is \"Name: \"",
            "**The plan is ready**",
            "The notes end with `ok`",
            "予定は以上です。",
        ] {
            for visible in MARKUP.into_iter().chain([sketch]) {
                let found = signs(reasoning, visible);
                assert_eq!(found, [Sign::BeginsWithMarkup], "{reasoning:?} {visible:?}");
                assert!(weak(&found));
                assert!(rest_of_the_reasoning(&found, visible, true), "no narration in a reply that calls a tool: {visible:?}");
                assert!(!rest_of_the_reasoning(&found, visible, false), "the reply, where it ends the turn: {visible:?}");
            }
        }
        // Beside another weak sign each decides for itself: the text that
        // closes the code block the reasoning left open, and holds a
        // reasoning tag, is the rest of the reasoning in any reply.
        let block = signs("The format:\n```\nIt ends here.", "<tool_call>\n{}\n```\nSo </think> closed it.");
        assert_eq!(block, [Sign::CodeBlockLeftOpen, Sign::BeginsWithMarkup]);
        assert!(weak(&block) && rest_of_the_reasoning(&block, "<tool_call>\n{}\n```\nSo </think> closed it.", false));
        assert!(!rest_of_the_reasoning(&block, "<tool_call>\n{}\nSo </think> closed it.", false), "no line closes the block");
    }

    /// A mark that closes what the reasoning quoted is no half of a
    /// quotation: a reply begins with a code block, a name in back ticks or
    /// a quoted word after it as after any other end. The verdict of a
    /// judge whose reasoning had ended on a draft of it, each in a code
    /// fence, was taken for the rest of the reasoning (two reviews of
    /// 2026-12-27: a draft fenced on lines of its own, then one fenced on
    /// one line, behind a colon or behind its last word).
    #[test]
    fn a_mark_that_closes_is_no_half_of_a_quotation() {
        const VERDICT: &str = "```json\n{\"verdict\": \"allow\"}\n```";
        for draft in [
            "So the verdict:\n```json\n{\"verdict\": \"allow\"}\n```",
            "So the verdict:\n```json {\"verdict\": \"allow\"}```",
            "So the verdict:\n```json {\"verdict\": \"allow\"} ```",
            "Verdict: ```json\n{\"verdict\": \"allow\"}\n```",
            "Verdict: ```{\"verdict\": \"allow\"}```",
            "So the verdict:\n```json\n{\"verdict\": \"allow\"}```",
            "So the verdict:\n```json\n{\"verdict\": \"allow\"} ```",
            "A fence is ``` in Markdown. The verdict:\n```json\n{\"verdict\": \"allow\"}\n```",
        ] {
            assert_eq!(signs(draft, VERDICT), [], "{draft:?}");
            assert_eq!(signs(draft, "`allow` is the verdict."), [], "{draft:?}");
        }
        // A fence with a word behind it opens a block of its own, whatever the reasoning ended on.
        for draft in ["The verdict goes into a fence:\n```", "The reply begins with ```", "So the verdict:\n```json"] {
            let found = signs(draft, VERDICT);
            assert!((found.is_empty() || weak(&found)) && !rest_of_the_reasoning(&found, VERDICT, false), "{draft:?} {found:?}");
        }
        // A fence that was spoken of, and a block closed behind its last
        // word: a weak sign, which takes no reply without a reasoning tag.
        let both = "A fence is ``` in Markdown. The verdict:\n```json\n{\"verdict\": \"allow\"} ```";
        assert_eq!(signs(both, VERDICT), [Sign::CodeBlockLeftOpen]);
        assert!(!rest_of_the_reasoning(&[Sign::CodeBlockLeftOpen], VERDICT, false) && !rest_of_the_reasoning(&[Sign::CodeBlockLeftOpen], VERDICT, true));
        for (reasoning, visible) in [
            ("The notes end with `ok`", "`limits.rs` sets it to 37."),
            ("The project is called \"Harbor\"", "\"Harbor\" is the project's name."),
            ("It doesn't say 'done'", "'Done' is what the file says."),
            ("The two are `a` and `b`", "`a` is the older one."),
            ("Its name is ``a`b``", "``a`b`` is its name."),
            ("Each line begins with `- `", "`- ` begins each line."),
            ("The label is \"Name: \"", "\"Name: \" is the label."),
            ("The reply:\n\"The harbor is quiet.\nThe limit is 37.\"", "\"Harbor\" is the project's name."),
            ("The file:\n    \"\"\"", "\"Harbor\" is the project's name."),
            ("Das Projekt heißt »Hafen«", "»Hafen« ist der Name des Projekts."),
        ] {
            assert_eq!(signs(reasoning, visible), [], "{reasoning:?} {visible:?}");
        }
        // The same marks where they open.
        for (reasoning, visible) in [
            ("The format:\n```", "```\nand then the call"),
            ("The message ends with ```", "```, so the call was cut"),
            ("The verdict:\n```\nallow\n```\nThe message ends with ```", "```, so the call was cut"),
            ("The message ends with ``", "``, so the call was cut"),
            ("The two are ``a`b`` and ``", "``c`d`` as well"),
            ("The two are `a` and `", "`tool_call` follows"),
            ("标签是`", "`tool_call`之后是调用"),
            ("The value is name=\"", "\"x\" was the last"),
            ("The word (\"", "\"Harbor\" is next"),
            ("It ends with '", "'x"),
            ("'", "'x"),
        ] {
            assert!(signs(reasoning, visible).contains(&Sign::QuoteCutInTwo), "{reasoning:?} {visible:?}");
        }
    }

    /// A quoted tag that was cut out leaves its two quotation marks on
    /// either side of the cut.
    #[test]
    fn a_quotation_cut_in_two_is_the_rest_of_the_reasoning() {
        assert_eq!(signs("the block ends with `", "` and then"), [Sign::MidSentence, Sign::QuoteCutInTwo, Sign::CodeSpanLeftOpen]);
        assert_eq!(signs("the block ends with `", "`tool_call` follows"), [Sign::QuoteCutInTwo, Sign::CodeSpanLeftOpen]);
        assert_eq!(signs("it says “", "”which is odd"), [Sign::QuoteCutInTwo]);
        assert_eq!(signs("it says «", "»which is odd"), [Sign::QuoteCutInTwo]);
        assert_eq!(signs("Die Nachricht beginnt mit »", "«, und danach nichts"), [Sign::MidSentence, Sign::QuoteCutInTwo]);
        assert_eq!(signs("it says «", "», which is odd"), [Sign::MidSentence, Sign::QuoteCutInTwo]);
        assert_eq!(signs("it says \"", "'which is odd"), [], "another mark closes nothing");
    }

    /// The end of the reasoning opens a reasoning tag that nothing closes:
    /// the closing one was taken for the reasoning's end. The tag a server
    /// leaves at the reasoning's own start is none the model wrote, and
    /// what the reasoning quoted long before its end is not read.
    #[test]
    fn a_reasoning_tag_left_open_at_the_reasonings_end_is_a_sign() {
        assert_eq!(signs("Templates wrap it: <think> the thought ", "Then the answer"), [Sign::TagLeftOpen]);
        assert_eq!(signs("Templates wrap it: <think> the thought </think> and so on.", "Then the answer"), []);
        assert_eq!(signs("<think> I read the file. It is 37.", "The limit is 37."), [], "the reasoning's own opening");
        let long_ago = format!("A template writes <think> first. {} So the limit is 37.", "The file has many lines. ".repeat(20));
        assert_eq!(signs(&long_ago, "The limit is 37."), []);
        // One that is quoted whole is a tag the reasoning speaks of.
        for spoken_of in [
            "The template begins with `<think>`. I say so.",
            "It opens with \"<think>\", and I say so.",
            "The tags are `<think>` and `<answer>`.",
            "It asks what \"starts with <think>\" means. I explain it.",
            "It asks what “starts with <think> and ends” means. I explain it.",
            "It's the '<think>' tag. I say so.",
            "Il parle de « <think> ». Je le dis.",
            "Es geht um »<think>«. Ich sage es.",
            "The line is `<think>...` and I say so.",
            "It counts the `<think>`s of a text. I say so.",
        ] {
            assert_eq!(signs(spoken_of, "The template begins with a tag."), [], "{spoken_of:?}");
        }
        for left_open in [
            "It writes `<think> the thought",
            "It writes \"<think> the thought",
            "The format:\n<think>\nthe thought",
            // The line above, and a span or a quotation that opens behind the tag, close nothing.
            "The format is:\n```\n<think>I read `limits.rs`.",
            "It writes `<think>I read `limits.rs`.",
            "It writes \"<think>I read the \"limits\".",
            // The end of a quotation that an earlier line began opens nothing here.
            "wie „Hafen\noder Bucht“ zeigt: <think>I read “limits”.",
        ] {
            assert!(signs(left_open, "Then the answer").contains(&Sign::TagLeftOpen), "{left_open:?}");
        }
        assert_eq!(signs("It writes `<think>` and then `the thought", "Then the answer"), [Sign::CodeSpanLeftOpen]);
    }

    /// A reasoning that stops inside a sentence, and a visible text that
    /// goes on in lower case, are one sentence cut in two. A reasoning
    /// that ended its sentence, and a text that begins with a capital,
    /// are not.
    #[test]
    fn a_sentence_that_goes_on_in_lower_case_is_the_rest_of_the_reasoning() {
        assert_eq!(signs("the closing tag is", "what ends the block, so the rest"), [Sign::GoesOnInLowerCase]);
        assert_eq!(signs("the closing tag is", "What ends the block is the tag."), []);
        assert_eq!(signs("I have the answer.", "it is 37"), []);
        assert_eq!(signs("Let me answer:", "it is 37"), []);
        assert_eq!(signs("答えは次の通り。", "it is 37"), []);
        assert_eq!(signs("the limit, as read,", "is 37"), [Sign::GoesOnInLowerCase], "a comma ends no sentence");
        for ended in ["Le fichier dit « fait »", "Die Datei sagt »fertig«", "Die Datei sagt ›fertig‹", "Filen säger »klart»"] {
            assert_eq!(signs(ended, "it is 37"), [], "{ended:?}");
        }
        for opens in ["le fichier dit «", "die Datei sagt »", "the file says “", "the file says \""] {
            assert_eq!(signs(opens, "fait"), [Sign::GoesOnInLowerCase], "a mark that opens ends no sentence: {opens:?}");
        }
        // Alone it is weak; beside another sign the other decides.
        assert!(weak(&signs("the closing tag is", "what ends the block")));
        assert!(!weak(&signs("the block ends with `", "` and then")) && !weak(&[]));
    }

    /// A reasoning that stops inside a code span or a code block it opened
    /// was cut there: a model that sketches a chat template writes the
    /// tags inside one, and the visible text then begins with the rest of
    /// the sketch, which no other sign sees. The sign is weak: a careless
    /// last line shows it too.
    #[test]
    fn a_reasoning_that_stops_inside_a_code_span_or_a_code_block_shows_a_weak_sign() {
        let span = signs("In the template the assistant turn is:\n\n`<|user|>{prompt}<|assistant|>", "{reasoning}</think>{answer}`\n\nAnother family writes it");
        assert_eq!(span, [Sign::CodeSpanLeftOpen]);
        let block = signs("The template:\n```\n<|assistant|>", "{reasoning}\n```\nSo the block ends there.");
        assert_eq!(block, [Sign::CodeBlockLeftOpen]);
        assert!(weak(&span) && weak(&block));
        // A span or a block the reasoning closed is none, nor is a block's own last line.
        assert_eq!(signs("I will call `file_read` on `limits.rs`.", "The limit is 37."), []);
        assert_eq!(signs("The file:\n```\nLIMIT = 37\n```", "The limit is 37."), []);
        assert_eq!(signs("One earlier line has ` a stray tick.\nThe last line has none.", "The limit is 37."), []);
        assert_eq!(signs("Its name is ``a`b``.", "The limit is 37."), [], "a span of two back ticks holds one");
        for closed in ["The file:\n```LIMIT = 37```", "The file: ```\nLIMIT = 37\n```", "The file:\n```\nLIMIT = 37```"] {
            assert_eq!(signs(closed, "The limit is 37."), [], "{closed:?}");
        }
    }

    /// Weak signs decide at the reply's end: the text closes what the
    /// reasoning left open, and the reply calls a tool or the text holds a
    /// reasoning tag. A reply in lower case, or one after a careless last
    /// line of reasoning, is the reply.
    #[test]
    fn weak_signs_decide_at_the_replys_end() {
        let span = [Sign::CodeSpanLeftOpen];
        let rest = "{reasoning}</think>{answer}`\n\nAnother family writes it";
        assert!(rest_of_the_reasoning(&span, rest, false) && rest_of_the_reasoning(&span, rest, true), "the text holds a reasoning tag");
        assert!(!rest_of_the_reasoning(&span, "`limits.rs` sets the limit.", true), "a step's narration after a careless last line");
        assert!(!rest_of_the_reasoning(&span, "The limit is 37.\n`LIMIT` says so, as </think> would not.", true), "the first line closes no span");
        let block = [Sign::CodeBlockLeftOpen];
        assert!(rest_of_the_reasoning(&block, "{reasoning}</think>\n```\nSo it ends.", false));
        assert!(!rest_of_the_reasoning(&block, "{reasoning}\n```\nSo it ends.", true), "no reasoning tag in it");
        assert!(!rest_of_the_reasoning(&block, "The limit is 37, and </think> is a tag.", true), "no line closes the block");
        let lower = [Sign::GoesOnInLowerCase];
        assert!(rest_of_the_reasoning(&lower, "and then the file", true) && !rest_of_the_reasoning(&lower, "ok, done", false));
        assert!(rest_of_the_reasoning(&lower, "and so </think> closes it", false));
    }

    /// The cut is read once enough of the visible text is here: three
    /// characters past its white space, a tag's length when it begins
    /// with `<` or with a mark that may be the reply's own, or all of it
    /// when the reply has ended.
    #[test]
    fn the_cut_is_read_once_enough_of_the_text_has_arrived() {
        let reasoning = "the tag is `";
        assert_eq!(read(reasoning, "", false), None);
        assert_eq!(read(reasoning, "\n\n", false), None);
        assert_eq!(read(reasoning, "`", false), None, "one character says nothing yet");
        assert_eq!(read(reasoning, "\n `.", false), None);
        assert_eq!(read(reasoning, "\n `.e", false), None, "whether the mark closes again is waited for");
        assert_eq!(read(reasoning, "\n `.e", true), Some(vec![Sign::QuoteCutInTwo, Sign::CodeSpanLeftOpen]), "`.env` is a name, and no sentence's end");
        assert_eq!(read(reasoning, &format!("`. The call{}", " ".repeat(48)), false), Some(vec![Sign::MidSentence, Sign::QuoteCutInTwo, Sign::CodeSpanLeftOpen]));
        assert_eq!(read("I think.", "`, ", false), None);
        // One that has not closed is waited for to the line's end, or 200 characters.
        let long = "`. .venv/bin/activate && pip install -r requirements.txt && python -m app";
        assert_eq!(read("I think.", long, false), None);
        assert_eq!(read("I think.", &format!("{long}` starts it."), false), Some(vec![]));
        assert_eq!(read("I think.", &format!("{long}\nand so on"), false), Some(vec![Sign::MidSentence]));
        assert_eq!(read("I think.", &format!("{long}{}", " x".repeat(70)), false), Some(vec![Sign::MidSentence]));
        assert_eq!(read(reasoning, long, false), Some(vec![Sign::MidSentence, Sign::QuoteCutInTwo, Sign::CodeSpanLeftOpen]), "the reasoning left it open");
        assert_eq!(read("I think.", "`, ` separates the values, and nothing else does it.", false), Some(vec![]));
        assert_eq!(read(reasoning, "<tool_c", false), None, "a tag is waited for");
        assert_eq!(read("I think.", "<tool_c", true), Some(vec![]), "the reply ended: what is here is read");
        assert_eq!(read("I think.", &format!("<tool_call>{}", " ".repeat(48)), false), Some(vec![Sign::BeginsWithMarkup]));
        assert_eq!(read("I think of", &format!("<tool_call>{}", " ".repeat(48)), false), Some(vec![Sign::MarkupMidSentence]));
        assert_eq!(read("I think.", "", true), Some(vec![]), "no visible text, no cut");
        assert_eq!(read("I think.", "The", false), Some(vec![]));
    }

    /// The rule over a file of cuts, one a line: a label, the end of a
    /// reasoning and the start of the visible text, each in hex, parted
    /// by tabs, and `tool` where the reply went on to call one. It prints
    /// how many of each label are taken for the rest of the reasoning, as
    /// the parser takes them (a weak sign by what the reply's end shows),
    /// and by which signs, and fails when a line labelled `normal… last
    /// step` is: such a reply's turn would have been cut. A step that
    /// calls a tool loses a line of narration to a wrong guess, and its
    /// count is printed. The file is
    /// made from replies that were kept (a model gateway's records, a
    /// test's runs), which stay outside the repository:
    /// `EMBRA_SPILL_CUTS=<file> cargo test -p embra-brain the_rule_over_a_file_of_cuts -- --ignored --nocapture`.
    /// With `EMBRA_SPILL_CUTS_LINES` set it prints the lines that show a
    /// sign as well, by their numbers.
    #[test]
    #[ignore = "reads a file of recorded cuts named by EMBRA_SPILL_CUTS"]
    fn the_rule_over_a_file_of_cuts() {
        let path = std::env::var("EMBRA_SPILL_CUTS").expect("EMBRA_SPILL_CUTS names the file");
        let unhex = |hex: &str| -> String {
            let bytes: Vec<u8> = (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex")).collect();
            String::from_utf8(bytes).expect("UTF-8")
        };
        let lines = std::env::var_os("EMBRA_SPILL_CUTS_LINES").is_some();
        let mut counts: std::collections::BTreeMap<String, (usize, usize, std::collections::BTreeMap<String, usize>)> = std::collections::BTreeMap::new();
        for (number, line) in std::fs::read_to_string(&path).expect("the file reads").lines().enumerate() {
            let mut parts = line.split('\t');
            let (Some(label), Some(reasoning), Some(visible)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let calls_a_tool = parts.next() == Some("tool");
            let visible = unhex(visible);
            let mut found = signs(&unhex(reasoning), &visible);
            if weak(&found) && !rest_of_the_reasoning(&found, &visible, calls_a_tool) {
                found.clear();
            }
            if lines && !found.is_empty() {
                println!("line {} {found:?}", number + 1);
            }
            let row = counts.entry(label.to_string()).or_default();
            row.0 += 1;
            row.1 += usize::from(!found.is_empty());
            for sign in found {
                *row.2.entry(format!("{sign:?}")).or_default() += 1;
            }
        }
        let mut wrong = 0;
        for (label, (all, flagged, by_sign)) in &counts {
            println!("{label:40} {flagged:5} of {all:5}   {by_sign:?}");
            if label.starts_with("normal") && label.contains("last step") {
                wrong += flagged;
            }
        }
        assert_eq!(wrong, 0, "a turn's last reply that was kept as normal is taken for the rest of its reasoning");
    }
}
