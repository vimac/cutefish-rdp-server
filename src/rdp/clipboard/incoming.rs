//! The paste half of the clipboard: which of the client's formats to fetch for
//! one copy, and pairing the answers with the requests.
//!
//! A `FormatDataResponse` names no format: it answers the oldest unanswered
//! `FormatDataRequest` ([MS-RDPECLIP] 3.1.5.4.2). Requests are therefore kept
//! in a FIFO, as the IronRDP core keeps its own, so that a second copy
//! announced before the first is answered cannot shift the pairing. The file
//! list is requested like any format and belongs in that FIFO as well: the
//! core delivers a usable one through `on_remote_file_list`, a failed one like
//! any other answer.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardFormatName};

use crate::clipboard::adapter::{self, Decoded};
use crate::clipboard::Content;

/// How long an answer to a requested format is awaited. The core puts no
/// deadline on format data, so without one a request the client never answers
/// would take the answer of every later copy.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

/// Requests this side keeps outstanding at most. The core fails the request
/// that reaches its own limit of 64 on the spot, which would not be the oldest
/// one in the FIFO; staying well below keeps every answer paired.
const MAX_OUTSTANDING: usize = 32;

/// What came of the answer to a requested format.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// Requests of this copy are still outstanding.
    Waiting,
    /// The copy is complete.
    Ready(Content),
    /// The copy is complete and none of its formats was usable.
    Dropped,
}

/// Outcome of looking at the formats the client advertised for one copy.
enum Wanted {
    Nothing,
    /// The IronRDP core intercepts the answer to the file list and reports it
    /// through `on_remote_file_list`.
    FileList(ClipboardFormat),
    Representations(Vec<ClipboardFormat>),
}

/// One requested format, and until when its answer is awaited.
#[derive(Debug)]
struct Pending {
    format: ClipboardFormat,
    deadline: Instant,
}

/// Tracks the pastes this side initiated for the current connection.
#[derive(Debug, Default)]
pub struct IncomingPaste {
    /// Requests not yet answered, oldest first.
    pending: VecDeque<Pending>,
    /// Unanswered request count of each copy, oldest first.
    copies: VecDeque<usize>,
    /// Representations gathered for the copy currently being answered.
    gathered: Gathered,
}

/// The representations of one copy as they arrive.
#[derive(Debug, Default)]
struct Gathered {
    text: Option<String>,
    html: Option<String>,
    png: Option<Vec<u8>>,
}

impl IncomingPaste {
    /// The client announced a copy with `formats`; returns the formats to
    /// request, in the order to request them.
    pub fn begin(&mut self, formats: &[ClipboardFormat], now: Instant) -> Vec<ClipboardFormatId> {
        self.expire(now);
        let wanted = match wanted(formats) {
            Wanted::Nothing => return Vec::new(),
            Wanted::FileList(format) => vec![format],
            Wanted::Representations(formats) => formats,
        };
        // Only a client that stopped answering gets here, and its older
        // copies are worth less than this one.
        if self.pending.len() + wanted.len() > MAX_OUTSTANDING {
            tracing::warn!("too many unanswered clipboard requests; this copy is not requested");
            return Vec::new();
        }
        let requests: Vec<Pending> = wanted
            .into_iter()
            .map(|format| Pending {
                format,
                deadline: now + RESPONSE_TIMEOUT,
            })
            .collect();
        let ids = requests.iter().map(|request| request.format.id).collect();
        self.copies.push_back(requests.len());
        self.pending.extend(requests);
        ids
    }

    /// One requested format was answered; `data` is `None` when the client
    /// could not supply it.
    pub fn answer(&mut self, data: Option<&[u8]>, now: Instant) -> Answer {
        self.expire(now);
        let Some(request) = self.pending.pop_front() else {
            tracing::warn!(
                "a clipboard data response arrived that matches no request this side made"
            );
            return Answer::Waiting;
        };
        if is_file_list(&request.format) {
            // A usable file list is reported by [`Self::file_list`]; this one failed.
            tracing::warn!("the RDP client could not supply the file list it announced");
            return self.complete();
        }
        match data.map(|data| adapter::decode_remote(&request.format, data)) {
            Some(Ok(Some(decoded))) => self.gathered.keep(decoded),
            Some(Ok(None)) => {
                tracing::debug!(
                    format = request.format.id.value(),
                    "ignoring an unsupported clipboard payload"
                );
            }
            Some(Err(err)) => {
                tracing::warn!(error = %err, format = request.format.id.value(), "cannot decode an RDP clipboard payload");
            }
            None => {
                tracing::warn!(
                    format = request.format.id.value(),
                    "the RDP client could not supply a clipboard format it advertised"
                );
            }
        }
        self.complete()
    }

    /// The file list the oldest unanswered request asked for has arrived.
    /// `false` when no such request is outstanding, so the list belongs to no
    /// copy this side waits for.
    pub fn file_list(&mut self, now: Instant) -> bool {
        self.expire(now);
        if !self
            .pending
            .front()
            .is_some_and(|request| is_file_list(&request.format))
        {
            tracing::warn!("a file list arrived that matches no request this side made");
            return false;
        }
        self.pending.pop_front();
        self.complete();
        true
    }

    /// Give up on the requests the client left unanswered past their
    /// deadline. Nothing of such a copy is published: by now a newer copy may
    /// be the one on the client's clipboard.
    fn expire(&mut self, now: Instant) {
        while self
            .pending
            .front()
            .is_some_and(|request| now >= request.deadline)
        {
            // The condition just proved the request exists.
            let Some(request) = self.pending.pop_front() else {
                break;
            };
            tracing::warn!(
                format = request.format.id.value(),
                timeout = ?RESPONSE_TIMEOUT,
                "the RDP client did not answer a clipboard format request in time"
            );
            self.complete();
        }
    }

    /// Count one answered request of the oldest copy, and finish the copy
    /// once its last request is accounted for.
    fn complete(&mut self) -> Answer {
        match self.copies.front_mut() {
            Some(remaining) if *remaining > 1 => {
                *remaining -= 1;
                Answer::Waiting
            }
            Some(_) => {
                self.copies.pop_front();
                match std::mem::take(&mut self.gathered).into_content() {
                    Some(content) => Answer::Ready(content),
                    None => Answer::Dropped,
                }
            }
            None => Answer::Waiting,
        }
    }
}

impl Gathered {
    fn keep(&mut self, decoded: Decoded) {
        match decoded {
            Decoded::Text(text) => self.text = Some(text),
            Decoded::Html(html) => self.html = Some(html),
            Decoded::Png(png) => self.png = Some(png),
        }
    }

    fn into_content(self) -> Option<Content> {
        if self.text.is_some() || self.html.is_some() {
            return Some(Content::RichText {
                text: self.text,
                html: self.html,
            });
        }
        self.png.map(|png| Content::Image { png })
    }
}

fn is_file_list(format: &ClipboardFormat) -> bool {
    format.name.as_ref().map(|name| name.value()) == Some(ClipboardFormatName::FILE_LIST.value())
}

fn is_named(format: &ClipboardFormat, name: ClipboardFormatName) -> bool {
    format.name.as_ref().map(|format_name| format_name.value()) == Some(name.value())
}

fn wanted(formats: &[ClipboardFormat]) -> Wanted {
    if let Some(file_list) = formats.iter().find(|format| is_file_list(format)) {
        return Wanted::FileList(file_list.clone());
    }
    let text = formats
        .iter()
        .find(|format| format.id == ClipboardFormatId::CF_UNICODETEXT)
        .cloned();
    let html = formats
        .iter()
        .find(|format| is_named(format, ClipboardFormatName::HTML))
        .cloned();
    // Plain text and HTML travel together, so that a terminal and a word
    // processor can both paste one copy. Without either, a picture is taken.
    let mut wanted: Vec<ClipboardFormat> = text.into_iter().chain(html).collect();
    if wanted.is_empty() {
        wanted.extend(
            formats
                .iter()
                .find(|format| format.id == ClipboardFormatId::CF_DIBV5)
                .or_else(|| {
                    formats
                        .iter()
                        .find(|format| format.id == ClipboardFormatId::CF_DIB)
                })
                .cloned(),
        );
    }
    match wanted.is_empty() {
        true => Wanted::Nothing,
        false => Wanted::Representations(wanted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_cliprdr::pdu::OwnedFormatDataResponse;

    fn unicode() -> ClipboardFormat {
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)
    }

    fn html() -> ClipboardFormat {
        // The client picks the id of a registered format.
        ClipboardFormat::new(ClipboardFormatId(49155)).with_name(ClipboardFormatName::HTML)
    }

    fn image(id: ClipboardFormatId) -> ClipboardFormat {
        ClipboardFormat::new(id)
    }

    fn file_list() -> ClipboardFormat {
        ClipboardFormat::new(ClipboardFormatId(49156)).with_name(ClipboardFormatName::FILE_LIST)
    }

    fn text_wire(text: &str) -> Vec<u8> {
        OwnedFormatDataResponse::new_unicode_string(text)
            .data()
            .to_vec()
    }

    /// CF_HTML bytes as a client sends them, for whatever id the client picked.
    fn html_wire(fragment: &str) -> Vec<u8> {
        ironrdp_cliprdr_format::html::plain_html_to_cf_html(fragment).into_bytes()
    }

    fn rich_text(text: Option<&str>, html: Option<&str>) -> Content {
        Content::RichText {
            text: text.map(str::to_string),
            html: html.map(str::to_string),
        }
    }

    fn now() -> Instant {
        Instant::now()
    }

    #[test]
    fn plain_text_is_requested_and_decoded() {
        let mut paste = IncomingPaste::default();
        assert_eq!(
            paste.begin(
                &[unicode(), ClipboardFormat::new(ClipboardFormatId::CF_TEXT)],
                now()
            ),
            vec![ClipboardFormatId::CF_UNICODETEXT]
        );
        assert_eq!(
            paste.answer(Some(&text_wire("hi")), now()),
            Answer::Ready(rich_text(Some("hi"), None))
        );
    }

    #[test]
    fn text_and_html_are_both_requested_and_merged() {
        let mut paste = IncomingPaste::default();
        assert_eq!(
            paste.begin(
                &[html(), image(ClipboardFormatId::CF_DIB), unicode()],
                now()
            ),
            // The client's own ids, in the order they are requested.
            vec![ClipboardFormatId::CF_UNICODETEXT, ClipboardFormatId(49155)]
        );
        assert_eq!(paste.answer(Some(&text_wire("hi")), now()), Answer::Waiting);
        let wire = html_wire("<b>hi</b>");
        assert_eq!(
            paste.answer(Some(&wire), now()),
            Answer::Ready(rich_text(Some("hi"), Some("<b>hi</b>")))
        );
    }

    #[test]
    fn html_alone_is_taken_when_there_is_no_text() {
        let mut paste = IncomingPaste::default();
        assert_eq!(
            paste.begin(&[html()], now()),
            vec![ClipboardFormatId(49155)]
        );
        let wire = html_wire("<i>x</i>");
        assert_eq!(
            paste.answer(Some(&wire), now()),
            Answer::Ready(rich_text(None, Some("<i>x</i>")))
        );
    }

    #[test]
    fn an_image_is_taken_only_without_text_or_html() {
        let mut paste = IncomingPaste::default();
        // A word processor also offers a picture of the text it copies.
        assert_eq!(
            paste.begin(&[image(ClipboardFormatId::CF_DIBV5), unicode()], now()),
            vec![ClipboardFormatId::CF_UNICODETEXT]
        );
        assert_eq!(
            paste.begin(
                &[
                    image(ClipboardFormatId::CF_DIB),
                    image(ClipboardFormatId::CF_DIBV5)
                ],
                now()
            ),
            vec![ClipboardFormatId::CF_DIBV5]
        );
        assert_eq!(
            paste.begin(&[image(ClipboardFormatId::CF_DIB)], now()),
            vec![ClipboardFormatId::CF_DIB]
        );
    }

    #[test]
    fn a_file_list_is_requested_like_a_format() {
        let mut paste = IncomingPaste::default();
        assert_eq!(
            paste.begin(&[file_list(), unicode()], now()),
            vec![ClipboardFormatId(49156)]
        );
    }

    #[test]
    fn formats_this_server_cannot_use_are_not_requested() {
        let mut paste = IncomingPaste::default();
        assert_eq!(
            paste.begin(
                &[ClipboardFormat::new(ClipboardFormatId::CF_TEXT), html()],
                now()
            ),
            vec![ClipboardFormatId(49155)]
        );
        assert!(paste
            .begin(&[ClipboardFormat::new(ClipboardFormatId::CF_TEXT)], now())
            .is_empty());
        assert!(paste.begin(&[], now()).is_empty());
    }

    #[test]
    fn two_copies_in_a_row_keep_their_answers_paired() {
        // Firefox and Word announce one copy with two Format Lists in quick succession.
        let mut paste = IncomingPaste::default();
        paste.begin(&[unicode()], now());
        paste.begin(&[html(), unicode()], now());
        assert_eq!(
            paste.answer(Some(&text_wire("first")), now()),
            Answer::Ready(rich_text(Some("first"), None))
        );
        assert_eq!(
            paste.answer(Some(&text_wire("second")), now()),
            Answer::Waiting
        );
        let wire = html_wire("<b>second</b>");
        assert_eq!(
            paste.answer(Some(&wire), now()),
            Answer::Ready(rich_text(Some("second"), Some("<b>second</b>")))
        );
    }

    #[test]
    fn a_failed_format_does_not_take_the_others_down() {
        // Requests are answered in the order they were made: text first, then HTML.
        let mut paste = IncomingPaste::default();
        paste.begin(&[html(), unicode()], now());
        assert_eq!(paste.answer(None, now()), Answer::Waiting);
        assert_eq!(
            paste.answer(Some(&html_wire("<b>hi</b>")), now()),
            Answer::Ready(rich_text(None, Some("<b>hi</b>")))
        );

        let mut paste = IncomingPaste::default();
        paste.begin(&[html(), unicode()], now());
        assert_eq!(paste.answer(Some(&text_wire("hi")), now()), Answer::Waiting);
        assert_eq!(
            paste.answer(Some(b"not cf html".as_slice()), now()),
            Answer::Ready(rich_text(Some("hi"), None))
        );

        let mut paste = IncomingPaste::default();
        paste.begin(&[html(), unicode()], now());
        assert_eq!(paste.answer(None, now()), Answer::Waiting);
        assert_eq!(
            paste.answer(Some(b"not cf html".as_slice()), now()),
            Answer::Dropped
        );
    }

    #[test]
    fn a_usable_file_list_is_delivered_through_its_own_callback() {
        let mut paste = IncomingPaste::default();
        paste.begin(&[file_list()], now());
        assert!(paste.file_list(now()));
        // The copy is accounted for: nothing is left to pair a later answer with.
        assert_eq!(
            paste.answer(Some(&text_wire("stray")), now()),
            Answer::Waiting
        );
        assert_eq!(
            paste.begin(&[unicode()], now()),
            vec![ClipboardFormatId::CF_UNICODETEXT]
        );
        assert_eq!(
            paste.answer(Some(&text_wire("next copy")), now()),
            Answer::Ready(rich_text(Some("next copy"), None))
        );
    }

    #[test]
    fn a_failed_file_list_takes_its_place_in_the_queue() {
        // The core reports a file list the client failed to supply, or that it
        // cannot parse, as a failed answer to the oldest request.
        let mut paste = IncomingPaste::default();
        paste.begin(&[file_list()], now());
        paste.begin(&[unicode()], now());
        assert_eq!(paste.answer(None, now()), Answer::Dropped);
        assert_eq!(
            paste.answer(Some(&text_wire("text")), now()),
            Answer::Ready(rich_text(Some("text"), None))
        );

        let mut paste = IncomingPaste::default();
        paste.begin(&[file_list()], now());
        assert_eq!(paste.answer(Some(b"unparseable"), now()), Answer::Dropped);
    }

    #[test]
    fn a_file_list_nobody_waited_for_is_refused() {
        let mut paste = IncomingPaste::default();
        assert!(!paste.file_list(now()));
        // Nor does it take the place of a text answer.
        paste.begin(&[unicode()], now());
        assert!(!paste.file_list(now()));
        assert_eq!(
            paste.answer(Some(&text_wire("hi")), now()),
            Answer::Ready(rich_text(Some("hi"), None))
        );
    }

    #[test]
    fn an_answer_nobody_waited_for_is_ignored() {
        let mut paste = IncomingPaste::default();
        assert_eq!(paste.answer(Some(&text_wire("x")), now()), Answer::Waiting);
        assert_eq!(paste.answer(None, now()), Answer::Waiting);
    }

    #[test]
    fn an_unanswered_request_expires_without_shifting_later_copies() {
        // Both request text first, then HTML.
        let start = now();
        let mut paste = IncomingPaste::default();
        paste.begin(&[html(), unicode()], start);
        assert_eq!(
            paste.answer(Some(&text_wire("old")), start),
            Answer::Waiting
        );
        // Inside the deadline the HTML request is still pending and takes
        // the next answer, which is not HTML: the copy ends with its text.
        let almost = start + RESPONSE_TIMEOUT - Duration::from_millis(1);
        assert_eq!(
            paste.answer(Some(&text_wire("not html")), almost),
            Answer::Ready(rich_text(Some("old"), None))
        );

        let mut paste = IncomingPaste::default();
        paste.begin(&[html(), unicode()], start);
        assert_eq!(
            paste.answer(Some(&text_wire("old")), start),
            Answer::Waiting
        );
        // Past the deadline the HTML request is given up on before anything
        // is paired, and nothing of the abandoned copy is published.
        let later = start + RESPONSE_TIMEOUT;
        assert_eq!(
            paste.begin(&[unicode()], later),
            vec![ClipboardFormatId::CF_UNICODETEXT]
        );
        assert_eq!(
            paste.answer(Some(&text_wire("new")), later),
            Answer::Ready(rich_text(Some("new"), None))
        );
    }

    #[test]
    fn an_expired_file_list_request_is_not_paired_with_a_later_list() {
        let start = now();
        let mut paste = IncomingPaste::default();
        paste.begin(&[file_list()], start);
        assert!(!paste.file_list(start + RESPONSE_TIMEOUT));
    }

    #[test]
    fn a_client_that_stops_answering_cannot_pile_up_requests() {
        let mut paste = IncomingPaste::default();
        for _ in 0..MAX_OUTSTANDING / 2 {
            paste.begin(&[html(), unicode()], now());
        }
        assert_eq!(paste.pending.len(), MAX_OUTSTANDING);
        // The next copy is dropped as a whole rather than requested in part.
        assert!(paste.begin(&[html(), unicode()], now()).is_empty());
        assert!(paste.begin(&[file_list()], now()).is_empty());
        assert_eq!(paste.pending.len(), MAX_OUTSTANDING);
        assert_eq!(paste.copies.len(), MAX_OUTSTANDING / 2);
    }
}
