mod handlers_dispatcher;
mod rewrite_controller;

#[macro_use]
pub(crate) mod settings;

use self::handlers_dispatcher::SuspendedToken;
use self::rewrite_controller::{ElementDescriptor, HtmlRewriteController};
pub use self::settings::*;
use crate::base::SharedEncoding;
use crate::memory::{MemoryLimitExceededError, SharedMemoryLimiter};
use crate::parser::ParsingAmbiguityError;
use crate::rewritable_units::{
    Comment, Doctype, DocumentEnd, Element, EndTag, IncompleteUtf8Resync, TextChunk,
};
use crate::transform_stream::*;
use encoding_rs::Encoding;
use mime::Mime;
use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt::{self, Debug};
use thiserror::Error;

/// This is an encoding known to be ASCII-compatible.
///
/// Non-ASCII-compatible encodings (`UTF-16LE`, `UTF-16BE`, `ISO-2022-JP` and
/// `replacement`) are not supported by `lol_html`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AsciiCompatibleEncoding(&'static Encoding);

impl AsciiCompatibleEncoding {
    /// Returns `Some` if `Encoding` is ascii-compatible, or `None` otherwise.
    #[must_use]
    pub fn new(encoding: &'static Encoding) -> Option<Self> {
        encoding.is_ascii_compatible().then_some(Self(encoding))
    }

    fn from_mimetype(mime: &Mime) -> Option<Self> {
        let cs = mime.get_param("charset")?;
        Self::new(Encoding::for_label_no_replacement(cs.as_str().as_bytes())?)
    }

    /// Returns the most commonly used UTF-8 encoding.
    #[must_use]
    pub fn utf_8() -> Self {
        Self(encoding_rs::UTF_8)
    }

    #[must_use]
    pub(crate) fn get(self) -> &'static Encoding {
        self.0
    }
}

impl From<AsciiCompatibleEncoding> for &'static Encoding {
    fn from(ascii_enc: AsciiCompatibleEncoding) -> &'static Encoding {
        ascii_enc.0
    }
}

impl TryFrom<&'static Encoding> for AsciiCompatibleEncoding {
    type Error = ();

    fn try_from(enc: &'static Encoding) -> Result<Self, ()> {
        Self::new(enc).ok_or(())
    }
}

/// Returned from a content handler (as `Err(Box::new(SuspensionRequest))`) to
/// make the rewriter park the current rewritable unit and exit `write()`/
/// `end()` with [`RewritingError::Suspended`] instead of running the rest of
/// the handlers for it.
///
/// Unlike every other handler error, a suspension does **not** poison the
/// rewriter. The parked unit stays alive (reachable through the
/// `HtmlRewriter::suspended_*` accessors) until [`HtmlRewriter::resume`] is
/// called, which runs the remaining handlers for it and continues the
/// document.
///
/// This is the hook an embedder with asynchronous content handlers uses to
/// get out of `write()` without nesting an event loop inside it: park, return
/// to the real event loop, and `resume()` once the handler's pending work has
/// settled.
#[derive(Error, Debug)]
#[error("the content handler requested suspension")]
pub struct SuspensionRequest;

/// A compound error type that can be returned by [`write`] and [`end`] methods of the rewriter.
///
/// # Note
/// This error is unrecoverable (except for [`Suspended`](Self::Suspended)).
/// The rewriter instance will panic on attempt to use it after such an error.
///
/// This enum is marked `#[non_exhaustive]` so that future variants can be added in minor
/// releases. External `match` expressions on `RewritingError` must include a wildcard arm.
///
/// [`write`]: ../struct.HtmlRewriter.html#method.write
/// [`end`]: ../struct.HtmlRewriter.html#method.end
#[non_exhaustive]
#[derive(Error, Debug)]
pub enum RewritingError {
    /// See [`MemoryLimitExceededError`].
    ///
    /// [`MemoryLimitExceededError`]: struct.MemoryLimitExceededError.html
    #[error("{0}")]
    MemoryLimitExceeded(MemoryLimitExceededError),

    /// See [`ParsingAmbiguityError`].
    ///
    /// [`ParsingAmbiguityError`]: struct.ParsingAmbiguityError.html
    #[error("{0}")]
    ParsingAmbiguity(ParsingAmbiguityError),

    /// An error that was propagated from one of the content handlers.
    #[error("{0}")]
    ContentHandlerError(Box<dyn StdError + Send + Sync + 'static>),

    /// A content handler returned [`SuspensionRequest`]. The rewriter parked
    /// its state and returned early; it is **not** poisoned. Call
    /// [`HtmlRewriter::resume`] to continue.
    #[error("the rewriter is suspended on a content handler")]
    Suspended,
}

/// Maps a content handler's error onto [`RewritingError`], turning the
/// [`SuspensionRequest`] sentinel into [`RewritingError::Suspended`] so the
/// rest of the pipeline can match on the variant instead of downcasting.
#[inline]
pub(crate) fn content_handler_error(
    e: Box<dyn StdError + Send + Sync + 'static>,
) -> RewritingError {
    if e.is::<SuspensionRequest>() {
        RewritingError::Suspended
    } else {
        RewritingError::ContentHandlerError(e)
    }
}

/// `true` for the [`SuspensionRequest`] sentinel a content handler returns to
/// suspend the rewriter.
#[inline]
pub(crate) fn is_suspension_request(e: &(dyn StdError + Send + Sync + 'static)) -> bool {
    e.is::<SuspensionRequest>()
}

/// A streaming HTML rewriter.
///
/// # Example
/// ```
/// use lol_html::{element, HtmlRewriter, Settings};
///
/// let mut output = vec![];
///
/// {
///     let mut rewriter = HtmlRewriter::new(
///         // Rewrite insecure hyperlinks
///         Settings::new().append_element_content_handler(element!("a[href]", |el| {
///             let href = el
///                 .get_attribute("href")
///                 .unwrap()
///                 .replace("http:", "https:");
///
///             el.set_attribute("href", &href).unwrap();
///
///             Ok(())
///         })),
///         |c: &[u8]| output.extend_from_slice(c),
///     );
///
///     rewriter.write(b"<div><a href=").unwrap();
///     rewriter.write(b"http://example.com>").unwrap();
///     rewriter.write(b"</a></div>").unwrap();
///     rewriter.end().unwrap();
/// }
///
/// assert_eq!(
///     String::from_utf8(output).unwrap(),
///     r#"<div><a href="https://example.com"></a></div>"#
/// );
/// ```
pub struct HtmlRewriter<'h, O: OutputSink, H: HandlerTypes = LocalHandlerTypes> {
    stream: TransformStream<HtmlRewriteController<'h, H>, O>,
    poisoned: bool,
}

macro_rules! guarded {
    ($self:ident, $expr:expr) => {{
        assert!(
            !$self.poisoned,
            "Attempt to use the HtmlRewriter after a fatal error."
        );

        let res = $expr;

        // `Suspended` is the one non-fatal escape: the rewriter parked its
        // state and expects `resume()` to be called.
        if let Err(e) = &res {
            if !matches!(e, RewritingError::Suspended) {
                $self.poisoned = true;
            }
        }

        res
    }};
}

impl<'h, O: OutputSink, H: HandlerTypes> HtmlRewriter<'h, O, H> {
    /// Constructs a new rewriter with the provided `settings` that writes
    /// the output to the `output_sink`.
    ///
    /// # Note
    ///
    /// For the convenience the [`OutputSink`] trait is implemented for closures.
    ///
    /// [`OutputSink`]: trait.OutputSink.html
    pub fn new<'s>(settings: Settings<'h, 's, H>, output_sink: O) -> Self {
        let preallocated_parsing_buffer_size =
            settings.memory_settings.preallocated_parsing_buffer_size;
        let graceful_bail_out_on_memory_limit_exceeded = settings
            .memory_settings
            .graceful_bail_out_on_memory_limit_exceeded;
        let graceful_bail_out_on_content_handler_error =
            settings.graceful_bail_out_on_content_handler_error;
        let strict = settings.strict;

        let encoding = settings.encoding;
        let next_encoding = SharedEncoding::default();

        let memory_limiter =
            SharedMemoryLimiter::new(settings.memory_settings.max_allowed_memory_usage);

        let stream = TransformStream::new(TransformStreamSettings {
            transform_controller: HtmlRewriteController::from_settings(
                settings,
                &memory_limiter,
                &next_encoding,
            ),
            output_sink,
            preallocated_parsing_buffer_size,
            memory_limiter,
            encoding,
            next_encoding,
            strict,
            graceful_bail_out_on_memory_limit_exceeded,
            graceful_bail_out_on_content_handler_error,
        });

        HtmlRewriter {
            stream,
            poisoned: false,
        }
    }

    /// Writes a chunk of input data to the rewriter.
    ///
    /// # Panics
    ///  * If previous invocation of the method returned a [`RewritingError`]
    ///    (these errors are unrecoverable).
    ///
    /// [`RewritingError`]: errors/enum.RewritingError.html
    /// [`end`]: struct.HtmlRewriter.html#method.end
    #[inline]
    pub fn write(&mut self, data: &[u8]) -> Result<(), RewritingError> {
        guarded!(self, self.stream.write(data))
    }

    /// Finalizes the rewriting process.
    ///
    /// Should be called once the last chunk of the input is written.
    ///
    /// # Panics
    ///  * If previous invocation of [`write`] returned a [`RewritingError`] (these errors
    ///    are unrecoverable).
    ///
    /// [`RewritingError`]: errors/enum.RewritingError.html
    /// [`write`]: struct.HtmlRewriter.html#method.write
    #[inline]
    pub fn end(mut self) -> Result<(), RewritingError> {
        self.end_mut()
    }

    /// Same as [`end`](Self::end), but keeps the rewriter alive. Required
    /// when content handlers can suspend: the rewriter must survive an
    /// `Err(RewritingError::Suspended)` so [`resume`](Self::resume) can be
    /// called on it. No further `write` may follow.
    #[inline]
    pub fn end_mut(&mut self) -> Result<(), RewritingError> {
        guarded!(self, self.stream.end())
    }

    /// `true` if a content handler returned [`SuspensionRequest`] during the
    /// last `write()`/`end_mut()`/`resume()` call and the rewriter is
    /// waiting for [`resume`](Self::resume).
    #[inline]
    pub fn is_suspended(&self) -> bool {
        self.stream.is_suspended()
    }

    /// Continues a rewrite that a content handler suspended (see
    /// [`SuspensionRequest`]): runs the remaining handlers for the parked
    /// rewritable unit, serializes it, and keeps going until the suspended
    /// operation (`write` or `end_mut`) completes or another handler
    /// suspends.
    ///
    /// If the suspension happened during `write()`, the caller still has to
    /// call [`end_mut`](Self::end_mut) once this returns `Ok`.
    #[inline]
    pub fn resume(&mut self) -> Result<(), RewritingError> {
        guarded!(self, self.stream.resume())
    }

    /// The [`Element`] a handler is suspended on, if any. Its address is
    /// stable until the element's handlers all complete.
    pub fn suspended_element(&mut self) -> Option<&mut Element<'static, 'static, H>> {
        match self.stream.controller_mut().suspended_token_mut()? {
            SuspendedToken::Element { element, .. } => Some(element),
            _ => None,
        }
    }

    /// The [`EndTag`] a handler is suspended on, if any.
    pub fn suspended_end_tag(&mut self) -> Option<&mut EndTag<'static>> {
        match self.stream.controller_mut().suspended_token_mut()? {
            SuspendedToken::EndTag(end_tag) => Some(end_tag),
            _ => None,
        }
    }

    /// The [`TextChunk`] a handler is suspended on, if any.
    pub fn suspended_text_chunk(&mut self) -> Option<&mut TextChunk<'static>> {
        match self.stream.controller_mut().suspended_token_mut()? {
            SuspendedToken::TextChunk { chunk, .. } => Some(chunk),
            _ => None,
        }
    }

    /// The [`Comment`] a handler is suspended on, if any.
    pub fn suspended_comment(&mut self) -> Option<&mut Comment<'static>> {
        match self.stream.controller_mut().suspended_token_mut()? {
            SuspendedToken::Comment { comment, .. } => Some(comment),
            _ => None,
        }
    }

    /// The [`Doctype`] a handler is suspended on, if any.
    pub fn suspended_doctype(&mut self) -> Option<&mut Doctype<'static>> {
        match self.stream.controller_mut().suspended_token_mut()? {
            SuspendedToken::Doctype { doctype, .. } => Some(doctype),
            _ => None,
        }
    }

    /// The [`DocumentEnd`] a handler is suspended on, if any.
    pub fn suspended_document_end(&mut self) -> Option<&mut DocumentEnd<'static>> {
        match self.stream.controller_mut().suspended_token_mut()? {
            SuspendedToken::DocumentEnd(document_end) => Some(document_end),
            _ => None,
        }
    }
}

// NOTE: this opaque Debug implementation is required to make
// `.unwrap()` and `.expect()` methods available on Result
// returned by the `HtmlRewriterBuilder.build()` method.
impl<O: OutputSink, H: HandlerTypes> Debug for HtmlRewriter<'_, O, H> {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HtmlRewriter")
    }
}

fn handler_adjust_charset_on_meta_tag<'h, H: HandlerTypes>(
    encoding: SharedEncoding,
) -> (Cow<'h, crate::Selector>, ElementContentHandlers<'h, H>) {
    // HTML5 allows encoding to be set only once
    let mut found = false;

    let handler = move |el: &mut Element<'_, '_, H>| {
        if found {
            return Ok(());
        }

        let charset = el.get_attribute("charset").and_then(|cs| {
            AsciiCompatibleEncoding::new(Encoding::for_label_no_replacement(cs.as_bytes())?)
        });

        let charset = charset.or_else(|| {
            el.get_attribute("http-equiv")
                .filter(|http_equiv| http_equiv.eq_ignore_ascii_case("Content-Type"))
                .and_then(|_| {
                    AsciiCompatibleEncoding::from_mimetype(
                        &el.get_attribute("content")?.parse::<Mime>().ok()?,
                    )
                })
        });

        if let Some(charset) = charset {
            found = true;
            let _ = encoding.set(charset);
        }

        Ok(())
    };

    let content_handlers = ElementContentHandlers {
        element: Some(H::new_element_handler(handler)),
        comments: None,
        text: None,
    };

    (Cow::Owned("meta".parse().unwrap()), content_handlers)
}

/// Rewrites given `html` string with the provided `settings`.
///
/// # Example
///
/// ```
/// use lol_html::{rewrite_str, element, RewriteStrSettings};
///
/// let output = rewrite_str(
///     r#"<div><a href="http://example.com"></a></div>"#,
///     RewriteStrSettings::new().append_element_content_handler(element!("a[href]", |el| {
///         // Rewrite insecure hyperlinks
///         let href = el
///             .get_attribute("href")
///             .unwrap()
///             .replace("http:", "https:");
///
///         el.set_attribute("href", &href).unwrap();
///
///         Ok(())
///     })),
/// )
/// .unwrap();
///
/// assert_eq!(output, r#"<div><a href="https://example.com"></a></div>"#);
/// ```
pub fn rewrite_str<'h, 's, H: HandlerTypes>(
    html: &str,
    settings: impl Into<Settings<'h, 's, H>>,
) -> Result<String, RewritingError> {
    let settings = settings
        .into()
        .with_adjust_charset_on_meta_tag(false)
        .with_encoding(AsciiCompatibleEncoding::utf_8());

    rewrite_str_utf8(html, settings)
}

#[inline(never)]
fn rewrite_str_utf8<H: HandlerTypes>(
    html: &str,
    settings: Settings<'_, '_, H>,
) -> Result<String, RewritingError> {
    let mut out = String::new();
    out.try_reserve(html.len())
        .map_err(|_| RewritingError::MemoryLimitExceeded(MemoryLimitExceededError))?;

    let mut resync = IncompleteUtf8Resync::new();
    let mut rewriter = HtmlRewriter::new(settings, |chunk: &[u8]| {
        if resync.write_utf8_chunk(chunk, |s| out.push_str(s)).is_err() {
            // this shouldn't fail, because we've got UTF-8 input and blocked encoding changes
            out.push('\u{FFFD}');
        }
    });

    rewriter.write(html.as_bytes())?;
    rewriter.end()?;

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::TextType;
    use crate::html_content::ContentType;
    use crate::test_utils::{ASCII_COMPATIBLE_ENCODINGS, NON_ASCII_COMPATIBLE_ENCODINGS, Output};
    use encoding_rs::{Encoding, WINDOWS_1252};
    use itertools::Itertools;
    use static_assertions::assert_impl_all;
    use std::convert::TryInto;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // Assert that HtmlRewriter with `SendHandlerTypes` is `Send`.
    assert_impl_all!(crate::send::HtmlRewriter<'_, Box<dyn FnMut(&[u8]) + Send + 'static>>: Send);

    fn write_chunks<O: OutputSink>(
        mut rewriter: HtmlRewriter<'_, O>,
        encoding: &'static Encoding,
        chunks: &[&str],
    ) {
        for chunk in chunks {
            let (chunk, _, _) = encoding.encode(chunk);

            rewriter.write(&chunk).unwrap();
        }

        rewriter.end().unwrap();
    }

    fn rewrite_html_bytes(html: &[u8], settings: Settings<'_, '_>) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(html.len());

        let mut rewriter = HtmlRewriter::new(settings, |c: &[u8]| out.extend_from_slice(c));

        rewriter.write(html).unwrap();
        rewriter.end().unwrap();

        out
    }

    #[allow(clippy::drop_non_drop)]
    #[test]
    fn handlers_lifetime_covariance() {
        // This test checks that if you have a handler with a lifetime larger than `'a` then you can
        // use it in a place where a handler of lifetime `'a` is expected. If the code below
        // compiles, then this condition holds.

        let x = AtomicUsize::new(0);

        let el_handler_static = element!("foo", |_| Ok(()));
        let el_handler_local = element!("foo", |_| {
            x.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });

        let doc_handler_static = end!(|_| Ok(()));
        let doc_handler_local = end!(|_| {
            x.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });

        let settings = Settings::new()
            .with_encoding(AsciiCompatibleEncoding::utf_8())
            .with_strict(false)
            .with_adjust_charset_on_meta_tag(false)
            .append_document_content_handler(doc_handler_static)
            .append_document_content_handler(doc_handler_local)
            .append_element_content_handler(el_handler_static)
            .append_element_content_handler(el_handler_local);
        let rewriter = HtmlRewriter::new(settings, |_: &[u8]| ());

        drop(rewriter);

        drop(x);
    }

    #[test]
    fn rewrite_html_str() {
        let res = rewrite_str::<LocalHandlerTypes>(
            "<!-- 42 --><div><!--hi--></div>",
            RewriteStrSettings::new()
                .append_element_content_handler(element!("div", |el| {
                    el.set_tag_name("span").unwrap();
                    Ok(())
                }))
                .append_element_content_handler(comments!("div", |c| {
                    c.set_text("hello").unwrap();
                    Ok(())
                })),
        )
        .unwrap();

        assert_eq!(res, "<!-- 42 --><span><!--hello--></span>");
    }

    #[test]
    fn rewrite_incorrect_self_closing() {
        let res = rewrite_str::<LocalHandlerTypes>(
            "<title /></title><div/></div><style /></style><script /></script>
            <br/><br><embed/><embed> <svg><a/><path/><path></path></svg>",
            RewriteStrSettings::new().append_element_content_handler(element!(
                "*:not(svg)",
                |el| {
                    el.set_attribute("s", if el.is_self_closing() { "y" } else { "n" })?;
                    el.set_attribute("c", if el.can_have_content() { "y" } else { "n" })?;
                    el.append("…", ContentType::Text);
                    Ok(())
                }
            )),
        )
        .unwrap();

        assert_eq!(
            res,
            r#"<title s="y" c="y">…</title><div s="y" c="y">…</div><style s="y" c="y">…</style><script s="y" c="y">…</script>
            <br s="y" c="n" /><br s="n" c="n"><embed s="y" c="n" /><embed s="n" c="n"> <svg><a s="y" c="n" /><path s="y" c="n" /><path s="n" c="y">…</path></svg>"#
        );
    }

    #[test]
    fn rewrite_arbitrary_settings() {
        let res = rewrite_str("<span>Some text</span>", Settings::new()).unwrap();
        assert_eq!(res, "<span>Some text</span>");
    }

    #[test]
    fn rewrite_non_utf8() {
        let text = "前<meta charset=latin1><span>中</span><!-- 後 -->";
        let rewritten = rewrite_str(
            text,
            Settings::new()
                .with_encoding(encoding_rs::BIG5.try_into().unwrap())
                .with_adjust_charset_on_meta_tag(true),
        )
        .unwrap();
        assert_eq!(rewritten, text);
    }

    #[test]
    fn non_ascii_compatible_encoding() {
        for encoding in &NON_ASCII_COMPATIBLE_ENCODINGS {
            assert_eq!(AsciiCompatibleEncoding::new(encoding), None);
        }
    }

    #[test]
    fn doctype_info() {
        for &enc in &ASCII_COMPATIBLE_ENCODINGS {
            let mut doctypes = Vec::default();

            {
                let rewriter = HtmlRewriter::new(
                    Settings::new()
                        // NOTE: unwrap() here is intentional; it also tests `Ascii::new`.
                        .with_encoding(enc.try_into().unwrap())
                        .append_document_content_handler(doctype!(|d| {
                            doctypes.push((d.name(), d.public_id(), d.system_id()));
                            Ok(())
                        })),
                    |_: &[u8]| {},
                );

                write_chunks(
                    rewriter,
                    enc,
                    &[
                        "<!doctype html1>",
                        "<!-- test --><div>",
                        r#"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 4.01//EN" "#,
                        r#""http://www.w3.org/TR/html4/strict.dtd">"#,
                        "</div><!DoCtYPe ",
                    ],
                );
            }

            assert_eq!(
                doctypes,
                &[
                    (Some("html1".into()), None, None),
                    (
                        Some("html".into()),
                        Some("-//W3C//DTD HTML 4.01//EN".into()),
                        Some("http://www.w3.org/TR/html4/strict.dtd".into())
                    ),
                    (None, None, None),
                ]
            );
        }
    }

    #[test]
    fn rewrite_start_tags() {
        for &enc in &ASCII_COMPATIBLE_ENCODINGS {
            let actual: String = {
                let mut output = Output::new(enc);

                let rewriter = HtmlRewriter::new(
                    Settings::new()
                        .with_encoding(enc.try_into().unwrap())
                        .append_element_content_handler(element!("*", |el| {
                            el.set_attribute("foo", "bar").unwrap();
                            el.prepend("<test></test>", ContentType::Html);
                            Ok(())
                        })),
                    |c: &[u8]| output.push(c),
                );

                write_chunks(
                    rewriter,
                    enc,
                    &[
                        "<!doctype html>\n",
                        "<html>\n",
                        "   <head></head>\n",
                        "   <body>\n",
                        "       <div>Test</div>\n",
                        "   </body>\n",
                        "</html>",
                    ],
                );

                output.into()
            };

            assert_eq!(
                actual,
                concat!(
                    "<!doctype html>\n",
                    "<html foo=\"bar\"><test></test>\n",
                    "   <head foo=\"bar\"><test></test></head>\n",
                    "   <body foo=\"bar\"><test></test>\n",
                    "       <div foo=\"bar\"><test></test>Test</div>\n",
                    "   </body>\n",
                    "</html>",
                )
            );
        }
    }

    #[test]
    fn rewrite_document_content() {
        for &enc in &ASCII_COMPATIBLE_ENCODINGS {
            let actual: String = {
                let mut output = Output::new(enc);

                let rewriter = HtmlRewriter::new(
                    Settings::new()
                        .with_encoding(enc.try_into().unwrap())
                        .append_document_content_handler(doc_comments!(|c| {
                            c.set_text(&(c.text() + "1337")).unwrap();
                            Ok(())
                        }))
                        .append_document_content_handler(doc_text!(|c| {
                            if c.last_in_text_node() {
                                c.after("BAZ", ContentType::Text);
                            }

                            Ok(())
                        })),
                    |c: &[u8]| output.push(c),
                );

                write_chunks(
                    rewriter,
                    enc,
                    &[
                        "<!doctype html>\n",
                        "<!-- hey -->\n",
                        "<html>\n",
                        "   <head><!-- aloha --></head>\n",
                        "   <body>\n",
                        "       <div>Test</div>\n",
                        "   </body>\n",
                        "   <!-- bonjour -->\n",
                        "</html>Pshhh",
                    ],
                );

                output.into()
            };

            assert_eq!(
                actual,
                concat!(
                    "<!doctype html>\nBAZ",
                    "<!-- hey 1337-->\nBAZ",
                    "<html>\n",
                    "   BAZ<head><!-- aloha 1337--></head>\n",
                    "   BAZ<body>\n",
                    "       BAZ<div>TestBAZ</div>\n",
                    "   BAZ</body>\n",
                    "   BAZ<!-- bonjour 1337-->\nBAZ",
                    "</html>PshhhBAZ",
                )
            );
        }
    }

    #[test]
    fn rewrite_text_types() {
        for &enc in &ASCII_COMPATIBLE_ENCODINGS {
            let actual: String = {
                let mut output = Output::new(enc);

                let rewriter = HtmlRewriter::new(
                    Settings::new()
                        .with_encoding(enc.try_into().unwrap())
                        .append_document_content_handler(doc_text!(|c| {
                            let replace = match c.text_type() {
                                TextType::PlainText => 'P',
                                TextType::RCData => 'r',
                                TextType::RawText => 'R',
                                TextType::ScriptData => 'S',
                                TextType::Data => '.',
                                TextType::CDataSection => 'C',
                            };
                            let mut replaced: String = c
                                .as_str()
                                .chars()
                                .map(|c| if c == '\n' { c } else { replace })
                                .collect();
                            if c.last_in_text_node() {
                                replaced.push(';');
                            }
                            c.set_str(replaced);

                            Ok(())
                        })),
                    |c: &[u8]| output.push(c),
                );

                write_chunks(
                    rewriter,
                    enc,
                    &[
                        "\n  <!doctype html> <title>rcdata</titlenot> <!--no comment rcdata</title>",
                        "\n   <textarea>rc<x> --><!--no comment </TEXTAREA> ",
                        "\n   body <!--> 1 </> 2 <noscript>nnnn</noscript>",
                        "\n  <script>scr</script> <style>style</style>",
                        "\n  <script><!-- scr --></script> <style>/*<![CDATA[*/ style /*]]>*/</style>",
                        "\n  <svg> body <![CDATA[ cdata ]]> body",
                        "\n  <script>scr</script> <style>style</style>",
                        "\n  <script><!-- com -->s</script> <style>/*<![CDATA[*/ style /*]]>*/</style>",
                        "\n  </svg>",
                    ],
                );

                output.into()
            };

            assert_eq!(
                actual,
                "\
                \n..;<!doctype html>.;<title>rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr;</title>\
                \n...;<textarea>rrrrrrrrrrrrrrrrrrrrrrrr;</TEXTAREA>.\
                \n........;<!-->...;</>...;<noscript>RRRR;</noscript>\
                \n..;<script>SSS;</script>.;<style>RRRRR;</style>\
                \n..;<script>SSSSSSSSSSSS;</script>.;<style>RRRRRRRRRRRRRRRRRRRRRRRRRRR;</style>\
                \n..;<svg>......;<![CDATA[CCCCCCC;]]>.....\
                \n..;<script>...;</script>.;<style>.....;</style>\
                \n..;<script><!-- com -->.;</script>.;<style>..;<![CDATA[CCCCCCCCCCC;]]>..;</style>\
                \n..;</svg>\
                "
            );
        }
    }

    #[test]
    fn handler_invocation_order() {
        let handlers_executed = Arc::new(Mutex::new(Vec::default()));

        macro_rules! create_handlers {
            ($sel:expr, $idx:expr) => {
                element!($sel, {
                    let handlers_executed = ::std::sync::Arc::clone(&handlers_executed);

                    move |_| {
                        handlers_executed.lock().unwrap().push($idx);
                        Ok(())
                    }
                })
            };
        }

        let _res = rewrite_str(
            "<div><span foo></span></div>",
            RewriteStrSettings::new()
                .append_element_content_handler(create_handlers!("div span", 0))
                .append_element_content_handler(create_handlers!("div > span", 1))
                .append_element_content_handler(create_handlers!("span", 2))
                .append_element_content_handler(create_handlers!("[foo]", 3))
                .append_element_content_handler(create_handlers!("div span[foo]", 4)),
        )
        .unwrap();

        assert_eq!(*handlers_executed.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn write_esi_tags() {
        let res = rewrite_str(
            "<span><esi:include src=a></span>",
            RewriteStrSettings::new()
                .with_enable_esi_tags(true)
                .append_element_content_handler(element!("esi\\:include", |el| {
                    el.replace("?", ContentType::Text);
                    Ok(())
                })),
        )
        .unwrap();

        assert_eq!(res, "<span>?</span>");
    }

    #[test]
    fn test_rewrite_adjust_charset_on_meta_tag_attribute_charset() {
        use crate::html_content::{ContentType, TextChunk};

        let enthusiastic_text_handler = || {
            doc_text!(move |text: &mut TextChunk<'_>| {
                let new_text = text.as_str().replace('!', "!!!");
                text.replace(&new_text, ContentType::Text);
                Ok(())
            })
        };

        let html: Vec<u8> = [
            r#"<meta charset="windows-1251"><html><head></head><body>I love "#
                .as_bytes()
                .to_vec(),
            vec![0xd5, 0xec, 0xb3, 0xcb, 0xdc],
            br"!</body></html>".to_vec(),
        ]
        .into_iter()
        .concat();

        let expected: Vec<u8> = html
            .iter()
            .copied()
            .flat_map(|c| match c {
                b'!' => vec![b'!', b'!', b'!'],
                c => vec![c],
            })
            .collect();

        let transformed_no_charset_adjustment: Vec<u8> = rewrite_html_bytes(
            &html,
            Settings::new().append_document_content_handler(enthusiastic_text_handler()),
        );

        // Without charset adjustment the response has to be corrupted:
        assert_ne!(transformed_no_charset_adjustment, expected);

        let transformed_charset_adjustment: Vec<u8> = rewrite_html_bytes(
            &html,
            Settings::new()
                .with_adjust_charset_on_meta_tag(true)
                .append_document_content_handler(enthusiastic_text_handler()),
        );

        // If it adapts the charset according to the meta tag everything will be correctly
        // encoded in windows-1251:
        assert_eq!(transformed_charset_adjustment, expected);
    }

    #[test]
    fn test_charset_switch_latency() {
        let html = b"<title>\xC3\xB0</title>\xC3\xB0<meta charset=latin1 attr='\xC3\xB0'>\xF0<meta attr='\xF0'>\xF0";

        struct Sink {
            out: Vec<u8>,
            charsets: Vec<(usize, AsciiCompatibleEncoding)>,
        }

        impl OutputSink for &mut Sink {
            fn handle_chunk(&mut self, chunk: &[u8]) {
                self.out.extend_from_slice(chunk);
            }

            fn set_encoding(&mut self, enc: AsciiCompatibleEncoding) {
                self.charsets.push((self.out.len(), enc));
            }
        }

        let mut sink = Sink {
            out: Vec::with_capacity(html.len()),
            charsets: vec![],
        };

        let mut rewriter = HtmlRewriter::new(
            Settings::new()
                .with_encoding(AsciiCompatibleEncoding::utf_8())
                .with_adjust_charset_on_meta_tag(true)
                .append_element_content_handler(element!("[attr]", |el| {
                    assert_eq!(el.get_attribute("attr").unwrap(), "ð");
                    Ok(())
                }))
                .append_document_content_handler(doc_text!(|text| {
                    assert!(matches!(text.as_str(), "ð" | ""));
                    Ok(())
                })),
            &mut sink,
        );

        rewriter.write(html).unwrap();
        rewriter.end().unwrap();

        assert_eq!(html, sink.out.as_slice());
        assert_eq!(
            &[
                (0, AsciiCompatibleEncoding::utf_8()),
                (50, WINDOWS_1252.try_into().unwrap())
            ],
            sink.charsets.as_slice()
        );
    }

    #[test]
    fn test_flush_before_charset_switch() {
        let html = b"<head>\xC3<meta charset=latin1>\xB0</head>";
        let rewritten = rewrite_html_bytes(
            html,
            Settings::new()
                .with_encoding(AsciiCompatibleEncoding::utf_8())
                .with_adjust_charset_on_meta_tag(true)
                .append_document_content_handler(doc_text!(|text| {
                    assert_ne!(text.as_str(), "ð");
                    Ok(())
                })),
        );
        assert_eq!(
            "<head>ï¿½<meta charset=latin1>°</head>",
            rewritten.iter().map(|&c| char::from(c)).collect::<String>()
        );
    }

    #[test]
    fn test_rewrite_adjust_charset_on_meta_tag_attribute_content_type() {
        use crate::html_content::{ContentType, TextChunk};

        let enthusiastic_text_handler = || {
            doc_text!(move |text: &mut TextChunk<'_>| {
                let new_text = text.as_str().replace('!', "!!!");
                text.replace(&new_text, ContentType::Text);
                Ok(())
            })
        };

        let html: Vec<u8> = [
            r#"<meta http-equiv="conTent-type" content="text/html; charset=windows-1251"><html><head>"#.as_bytes(),
            br#"<meta charset="utf-8"></head><body>I love "#, // second one should be ignored
            &[0xd5, 0xec, 0xb3, 0xcb, 0xdc],
            br"!</body></html>",
        ].concat();

        let expected: Vec<u8> = html
            .iter()
            .flat_map(|c| match c {
                b'!' => b"!!!",
                c => std::slice::from_ref(c),
            })
            .copied()
            .collect();

        let transformed_no_charset_adjustment: Vec<u8> = rewrite_html_bytes(
            &html,
            Settings::new().append_document_content_handler(enthusiastic_text_handler()),
        );

        // Without charset adjustment the response has to be corrupted:
        assert_ne!(transformed_no_charset_adjustment, expected);

        let transformed_charset_adjustment: Vec<u8> = rewrite_html_bytes(
            &html,
            Settings::new()
                .with_adjust_charset_on_meta_tag(true)
                .append_document_content_handler(enthusiastic_text_handler()),
        );

        // If it adapts the charset according to the meta tag everything will be correctly
        // encoded in windows-1251:
        assert_eq!(transformed_charset_adjustment, expected);
    }

    mod fatal_errors {
        use super::*;
        use crate::html_content::{Comment, ContentType};
        use crate::memory::MemoryLimitExceededError;
        use crate::rewritable_units::{Element, TextChunk};
        use std::cell::Cell;
        use std::rc::Rc;

        fn create_rewriter<O: OutputSink>(
            max_allowed_memory_usage: usize,
            output_sink: O,
        ) -> HtmlRewriter<'static, O> {
            HtmlRewriter::new(
                Settings::new()
                    .with_memory_settings(
                        MemorySettings::new()
                            .with_max_allowed_memory_usage(max_allowed_memory_usage)
                            .with_preallocated_parsing_buffer_size(0),
                    )
                    .append_element_content_handler(element!("*", |_| Ok(()))),
                output_sink,
            )
        }

        #[test]
        fn buffer_capacity_limit() {
            const MAX: usize = 100;

            let mut rewriter = create_rewriter(MAX, |_: &[u8]| {});

            // Use two chunks for the stream to force the usage of the buffer and
            // make sure to overflow it.
            let chunk_1 = format!("<img alt=\"{}", "l".repeat(MAX / 2));
            let chunk_2 = format!("{}\" />", "r".repeat(MAX / 2));

            rewriter.write(chunk_1.as_bytes()).unwrap();

            let write_err = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            match write_err {
                RewritingError::MemoryLimitExceeded(e) => assert_eq!(e, MemoryLimitExceededError),
                _ => panic!("{}", write_err),
            }
        }

        #[test]
        #[should_panic(expected = "Attempt to use the HtmlRewriter after a fatal error.")]
        fn poisoning_after_fatal_error() {
            const MAX: usize = 10;

            let mut rewriter = create_rewriter(MAX, |_: &[u8]| {});
            let chunk = format!("<img alt=\"{}", "l".repeat(MAX));

            rewriter.write(chunk.as_bytes()).unwrap_err();
            rewriter.end().unwrap_err();
        }

        fn create_rewriter_with_graceful_bail_out<O: OutputSink>(
            max_allowed_memory_usage: usize,
            output_sink: O,
        ) -> HtmlRewriter<'static, O> {
            HtmlRewriter::new(
                Settings::new()
                    .with_memory_settings(
                        MemorySettings::new()
                            .with_max_allowed_memory_usage(max_allowed_memory_usage)
                            .with_preallocated_parsing_buffer_size(0)
                            .with_graceful_bail_out_on_memory_limit_exceeded(true),
                    )
                    .append_element_content_handler(element!("*", |_| Ok(()))),
                output_sink,
            )
        }

        /// Exercises the bail-out path inside `Arena::append()`: with two chunks where the open
        /// tag spans both, the parser can't consume chunk 1, so it gets buffered. Chunk 2's
        /// append then exceeds the memory limit. The graceful bail-out should flush both chunks
        /// to the sink as-is, so the caller can continue the response.
        #[test]
        fn test_graceful_bail_out_in_buffer_append() {
            const MAX: usize = 100;

            let mut output = Vec::<u8>::new();
            let mut rewriter = create_rewriter_with_graceful_bail_out(MAX, |c: &[u8]| {
                output.extend_from_slice(c);
            });

            let chunk_1 = format!("<img alt=\"{}", "l".repeat(MAX / 2));
            let chunk_2 = format!("{}\" />", "r".repeat(MAX / 2));

            rewriter.write(chunk_1.as_bytes()).unwrap();

            let err = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            match err {
                RewritingError::MemoryLimitExceeded(e) => assert_eq!(e, MemoryLimitExceededError),
                _ => panic!("{}", err),
            }

            let expected: Vec<u8> = [chunk_1.as_bytes(), chunk_2.as_bytes()].concat();

            assert_eq!(output, expected);
        }

        /// Exercises the bail-out path inside `Arena::init_with()`: with no buffered data, the
        /// parser can't consume a chunk that ends with an unfinished tag *name* (the tag
        /// scanner keeps `tag_start` set, so everything from there onwards is unconsumed). The
        /// unconsumed bytes are bigger than the limit, so `init_with` fails. The graceful
        /// bail-out should flush the entire chunk to the sink as-is.
        #[test]
        fn test_graceful_bail_out_in_buffer_init_with() {
            const MAX: usize = 1;

            let mut output = Vec::<u8>::new();
            // No element handlers, so we avoid allocating the selectors VM stack which would
            // fail first with such a tight limit.
            let mut rewriter = HtmlRewriter::new(
                Settings::new().with_memory_settings(
                    MemorySettings::new()
                        .with_max_allowed_memory_usage(MAX)
                        .with_preallocated_parsing_buffer_size(0)
                        .with_graceful_bail_out_on_memory_limit_exceeded(true),
                ),
                |c: &[u8]| output.extend_from_slice(c),
            );

            // Unfinished tag name: the scanner can't call `finish_tag_name()` (no space or
            // `>`), so `tag_start` stays set and the whole chunk becomes unconsumed.
            let chunk = b"<im";

            let err = rewriter.write(chunk).unwrap_err();

            match err {
                RewritingError::MemoryLimitExceeded(e) => assert_eq!(e, MemoryLimitExceededError),
                _ => panic!("{}", err),
            }

            assert_eq!(output, chunk);
        }

        /// Exercises the bail-out path inside `Parser::parse()`: the selectors VM stack push
        /// exceeds the memory limit while processing the very first start tag, so the parser
        /// returns an error mid-chunk. The graceful bail-out flushes everything from
        /// `remaining_content_start` onwards, which (since no lexeme has been consumed yet)
        /// covers the whole chunk.
        #[test]
        fn test_graceful_bail_out_in_parser() {
            // Too small for even the initial selectors VM stack allocation.
            const MAX: usize = 16;

            let mut output = Vec::<u8>::new();
            let mut rewriter = create_rewriter_with_graceful_bail_out(MAX, |c: &[u8]| {
                output.extend_from_slice(c);
            });

            let chunk = b"<div>foo</div>";

            let err = rewriter.write(chunk).unwrap_err();

            match err {
                RewritingError::MemoryLimitExceeded(e) => assert_eq!(e, MemoryLimitExceededError),
                _ => panic!("{}", err),
            }

            assert_eq!(output, chunk);
        }

        /// Verifies that transformations applied to tokens processed before the failure point
        /// are preserved, and that the rest of the input is flushed as-is. This mirrors the
        /// contract the caller relies on: the sink contains the transformed prefix and the raw
        /// suffix, and feeding the next chunk of the original response continues it correctly.
        ///
        /// Uses a document-level comment handler (no selectors VM, so we don't burn memory on
        /// the VM stack) and the buffer-append bail-out path: chunk 1 contains a complete
        /// comment that the handler transforms, plus the start of an unfinished tag that gets
        /// buffered; chunk 2 then overflows the buffer.
        #[test]
        fn test_graceful_bail_out_preserves_prefix_transformations() {
            const MAX: usize = 100;

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_memory_settings(
                        MemorySettings::new()
                            .with_max_allowed_memory_usage(MAX)
                            .with_preallocated_parsing_buffer_size(0)
                            .with_graceful_bail_out_on_memory_limit_exceeded(true),
                    )
                    .append_document_content_handler(doc_comments!(|c| {
                        let text = c.text();
                        c.set_text(&format!("REWRITTEN-{text}")).unwrap();
                        Ok(())
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            // chunk_1: a complete comment that the handler will transform, followed by an
            // unfinished tag whose remaining bytes get buffered for the next write.
            let chunk_1 = format!("<!--hello--><img alt=\"{}", "l".repeat(50));
            // chunk_2: trying to append this to the buffer exceeds the limit.
            let chunk_2 = format!("{}\" />", "r".repeat(50));

            rewriter.write(chunk_1.as_bytes()).unwrap();

            let err = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            assert!(
                matches!(err, RewritingError::MemoryLimitExceeded(_)),
                "expected MemoryLimitExceeded, got {err}",
            );

            let output_str = std::str::from_utf8(&output).unwrap();

            // The comment must have been transformed (proves the prefix kept its handler
            // changes).
            assert!(
                output_str.contains("<!--REWRITTEN-hello-->"),
                "expected transformed comment, got {output_str:?}",
            );

            // The unfinished tag's bytes must be present raw (proves the bail-out flushed the
            // buffered + new bytes the caller had handed in).
            assert!(
                output_str.contains("<img alt=\""),
                "expected raw unfinished tag bytes, got {output_str:?}",
            );

            assert!(
                output_str.ends_with("\" />"),
                "expected raw closing of the tag at the end, got {output_str:?}",
            );

            // Sanity check: the bytes from the original input (minus what the handler
            // transformed) are all present. The transformed comment grew by some bytes; the
            // rest is byte-for-byte.
            let original_input_minus_comment =
                format!("<img alt=\"{}{}\" />", "l".repeat(50), "r".repeat(50),);

            assert!(
                output_str.contains(&original_input_minus_comment),
                "expected original (raw) suffix in output, got {output_str:?}",
            );
        }

        /// Sanity check: without the opt-in flag, the existing behavior is preserved (the
        /// sink does NOT receive the unprocessed bytes after a memory error).
        #[test]
        fn test_no_graceful_bail_out_by_default() {
            const MAX: usize = 100;

            let mut output = Vec::<u8>::new();
            // `create_rewriter` uses default MemorySettings: graceful bail-out is off.
            let mut rewriter = create_rewriter(MAX, |c: &[u8]| output.extend_from_slice(c));

            let chunk_1 = format!("<img alt=\"{}", "l".repeat(MAX / 2));
            let chunk_2 = format!("{}\" />", "r".repeat(MAX / 2));

            rewriter.write(chunk_1.as_bytes()).unwrap();
            let err = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            assert!(matches!(err, RewritingError::MemoryLimitExceeded(_)));
            // Sink received nothing: chunk_1 was buffered (never emitted), chunk_2 couldn't be
            // appended, and we didn't bail out gracefully.
            assert!(
                output.is_empty(),
                "without graceful bail-out the sink should be empty, got {output:?}",
            );
        }

        // --- Response reconstruction tests ---
        //
        // Each test below verifies that, after a `MemoryLimitExceeded` bail-out, the caller
        // can reconstruct the complete response by concatenating:
        //
        //   sink_output  +  unfed_remaining_bytes  ==  original_html
        //
        // The handlers used are no-ops, so serialized tokens are byte-for-byte identical to
        // the original input, and the assertion is an exact byte comparison.
        //
        // Note: CDATA sections (`<![CDATA[...]]>`) are not tested here because CDATA content
        // is emitted incrementally by the lexer (it only needs to buffer the partial `]]>`
        // closing marker, not the whole section), so it doesn't cause Arena growth.

        fn bail_out_settings(max_memory: usize) -> MemorySettings {
            MemorySettings::new()
                .with_max_allowed_memory_usage(max_memory)
                .with_preallocated_parsing_buffer_size(0)
                .with_graceful_bail_out_on_memory_limit_exceeded(true)
        }

        /// Feeds `html` to a graceful-bail-out rewriter in `chunk_size`-byte pieces. When
        /// `MemoryLimitExceeded` fires (during `write()` or `end()`), the remaining unfed
        /// bytes are appended verbatim to the sink output, simulating what a caller would do:
        /// stop using the poisoned rewriter and pipe the rest of the response directly.
        ///
        /// Panics if no `MemoryLimitExceeded` error fires (test misconfiguration).
        fn reconstruct_response_on_oom(
            html: &[u8],
            chunk_size: usize,
            settings: Settings<'_, '_>,
        ) -> Vec<u8> {
            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(settings, |c: &[u8]| output.extend_from_slice(c));

            let mut fed_bytes = 0;
            let mut hit_limit = false;

            for chunk in html.chunks(chunk_size) {
                match rewriter.write(chunk) {
                    Ok(()) => fed_bytes += chunk.len(),
                    Err(RewritingError::MemoryLimitExceeded(_)) => {
                        fed_bytes += chunk.len();
                        hit_limit = true;
                        break;
                    }
                    Err(e) => panic!("unexpected error: {e}"),
                }
            }

            if !hit_limit {
                // All writes succeeded; try `end()` which may trigger the error during final
                // buffer processing.
                if let Err(e) = rewriter.end() {
                    match e {
                        RewritingError::MemoryLimitExceeded(_) => hit_limit = true,
                        e => panic!("unexpected error: {e}"),
                    }
                }
            }

            assert!(
                hit_limit,
                "expected MemoryLimitExceeded but processing completed \
                 (memory limit too generous for this test)",
            );

            // Append bytes we never fed to the rewriter.
            output.extend_from_slice(&html[fed_bytes..]);

            output
        }

        /// Tag with a huge base64-encoded attribute value, the shape that caused
        /// INCIDENT-6638. The lexer buffers the entire tag until `>` is found; the buffer
        /// exceeds the memory limit before that.
        #[test]
        fn test_bail_out_reconstruct_huge_attribute() {
            let html = format!(
                "<p>Hello</p><img src=\"data:image/png;base64,{}\"><p>World</p>",
                "A".repeat(16384),
            );

            let reconstructed = reconstruct_response_on_oom(
                html.as_bytes(),
                512,
                Settings::new()
                    .with_memory_settings(bail_out_settings(8192))
                    .append_element_content_handler(element!("*", |_| Ok(()))),
            );

            assert_eq!(
                reconstructed,
                html.as_bytes(),
                "response with huge attribute must be reconstructable",
            );
        }

        /// Tag with hundreds of small attributes whose total length exceeds the memory limit.
        /// Same mechanism as the huge-attribute test (the lexer buffers the whole tag), just a
        /// different real-world shape.
        #[test]
        fn test_bail_out_reconstruct_many_attributes() {
            let attrs: String = (0..500)
                .map(|i| format!(" data-attr-{i}=\"value-{i}\""))
                .collect();
            let html = format!("<p>Hello</p><div{attrs}>inner</div><p>World</p>");

            let reconstructed = reconstruct_response_on_oom(
                html.as_bytes(),
                512,
                Settings::new()
                    .with_memory_settings(bail_out_settings(8192))
                    .append_element_content_handler(element!("*", |_| Ok(()))),
            );

            assert_eq!(
                reconstructed,
                html.as_bytes(),
                "response with many attributes must be reconstructable",
            );
        }

        /// Huge HTML comment (`<!-- ... -->`). The lexer buffers from `<!--` to `-->`, so a
        /// comment body larger than the limit overflows the Arena the same way a huge tag does.
        /// The comment handler puts the parser in lex mode for comments inside the outer
        /// `<div>`.
        #[test]
        fn test_bail_out_reconstruct_huge_comment() {
            let html = format!("<div>Before<!-- {} -->After</div>", "X".repeat(16384),);

            let reconstructed = reconstruct_response_on_oom(
                html.as_bytes(),
                512,
                Settings::new()
                    .with_memory_settings(bail_out_settings(8192))
                    .append_element_content_handler(comments!("div", |_| Ok(()))),
            );

            assert_eq!(
                reconstructed,
                html.as_bytes(),
                "response with huge comment must be reconstructable",
            );
        }

        /// Deeply nested non-void elements. Each `<div>` pushes a `StackItem` onto the
        /// selectors-VM stack; eventually the `LimitedVec` growth exceeds the memory limit.
        #[test]
        fn test_bail_out_reconstruct_deeply_nested() {
            let depth = 200;
            let open_tags: String = (0..depth).map(|_| "<div>".to_owned()).collect();
            let close_tags: String = (0..depth).map(|_| "</div>".to_owned()).collect();
            let html = format!("{open_tags}leaf{close_tags}");

            let reconstructed = reconstruct_response_on_oom(
                html.as_bytes(),
                512,
                Settings::new()
                    .with_memory_settings(bail_out_settings(4096))
                    .append_element_content_handler(element!("*", |_| Ok(()))),
            );

            assert_eq!(
                reconstructed,
                html.as_bytes(),
                "deeply nested response must be reconstructable",
            );
        }

        /// Many non-void start tags that are never closed: the selectors-VM stack grows
        /// without any pops, the same as deep nesting but a pattern more likely seen in
        /// broken or malicious HTML.
        #[test]
        fn test_bail_out_reconstruct_unclosed_tags() {
            let html: String = (0..200)
                .map(|i| format!("<span class=\"s{i}\">text "))
                .collect();

            let reconstructed = reconstruct_response_on_oom(
                html.as_bytes(),
                512,
                Settings::new()
                    .with_memory_settings(bail_out_settings(4096))
                    .append_element_content_handler(element!("*", |_| Ok(()))),
            );

            assert_eq!(
                reconstructed,
                html.as_bytes(),
                "response with unclosed tags must be reconstructable",
            );
        }

        // --- Content-handler-error bail-out tests ---
        //
        // These mirror the memory bail-out tests but with handler errors as the trigger. The
        // contract is the same: when `graceful_bail_out_on_content_handler_error = true`, the
        // sink receives every input byte the rewriter had been given before the error.

        /// An element handler that returns `Err` aborts the rewriter. With graceful bail-out
        /// enabled, the sink keeps every byte the caller had fed in, with the failing element
        /// and everything after it flushed raw (no transformation), and earlier elements
        /// transformed normally.
        #[test]
        fn test_graceful_bail_out_on_element_handler_error() {
            let html = b"<a>first</a><stop>middle</stop><b>last</b>";

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_graceful_bail_out_on_content_handler_error(true)
                    .append_element_content_handler(element!("a", |el| {
                        el.set_attribute("rewritten", "yes").unwrap();
                        Ok(())
                    }))
                    .append_element_content_handler(element!("stop", |_| Err(
                        "handler refused".into()
                    ))),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let err = rewriter.write(html).unwrap_err();

            assert!(
                matches!(err, RewritingError::ContentHandlerError(_)),
                "expected ContentHandlerError, got {err}",
            );

            // The full original bytes from `<stop>` onwards are present raw, and the `<a>` tag
            // before that has been transformed.
            let output_str = std::str::from_utf8(&output).unwrap();

            assert!(
                output_str.starts_with("<a rewritten=\"yes\">first</a>"),
                "expected transformed prefix, got {output_str:?}",
            );
            assert!(
                output_str.ends_with("<stop>middle</stop><b>last</b>"),
                "expected raw bytes from the failing tag onwards, got {output_str:?}",
            );
        }

        /// Without the opt-in flag, an element-handler error still aborts processing without
        /// flushing remaining bytes (existing behavior preserved).
        #[test]
        fn test_no_graceful_bail_out_on_content_handler_error_by_default() {
            let html = b"<a>first</a><stop>middle</stop>";

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new().append_element_content_handler(element!("stop", |_| Err(
                    "handler refused".into()
                ))),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let err = rewriter.write(html).unwrap_err();

            assert!(matches!(err, RewritingError::ContentHandlerError(_)));
            assert!(
                !output.ends_with(b"<stop>middle</stop>"),
                "without graceful bail-out the sink must NOT contain the failing tag, got {output:?}",
            );
        }

        /// A comment handler that returns `Err` is recoverable too. Comments live on the same
        /// `lexeme_consumed` path as elements, so this exercises the same restructured ordering.
        #[test]
        fn test_graceful_bail_out_on_comment_handler_error() {
            let html = b"<div>Before<!--FAIL-->After</div>";

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_graceful_bail_out_on_content_handler_error(true)
                    .append_element_content_handler(comments!("div", |_| {
                        Err("comment refused".into())
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let err = rewriter.write(html).unwrap_err();
            assert!(matches!(err, RewritingError::ContentHandlerError(_)));

            // The whole document is in the sink (handler error doesn't lose bytes).
            assert_eq!(output, html);
        }

        /// A handler error from `handle_end` arrives after `flush_remaining_input` has already
        /// emitted every input byte, so the sink already has the complete document. Bail-out
        /// just propagates the error without losing anything.
        #[test]
        fn test_graceful_bail_out_on_end_handler_error() {
            let html = b"<div>content</div>";

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_graceful_bail_out_on_content_handler_error(true)
                    .append_document_content_handler(end!(|_| Err("end refused".into()))),
                |c: &[u8]| output.extend_from_slice(c),
            );

            rewriter.write(html).unwrap();

            let err = rewriter.end().unwrap_err();

            assert!(matches!(err, RewritingError::ContentHandlerError(_)));
            // All input bytes already in sink before `handle_end()` runs.
            assert_eq!(output, html);
        }

        /// Reconstruction test: when a handler in the middle of a document errors, the sink
        /// output plus any unfed bytes must equal the original document.
        #[test]
        fn test_bail_out_reconstruct_handler_error_midstream() {
            let html = b"<p>before</p><div>middle</div><span>after</span>";

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_graceful_bail_out_on_content_handler_error(true)
                    .append_element_content_handler(element!("div", |_| {
                        Err("div refused".into())
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let err = rewriter.write(html).unwrap_err();
            assert!(matches!(err, RewritingError::ContentHandlerError(_)));

            assert_eq!(
                output, html,
                "response must be reconstructable byte-for-byte when handler errors midstream",
            );
        }

        /// The two bail-out flags are independent: enabling content-handler bail-out does not
        /// affect memory-limit behavior, and vice versa.
        #[test]
        fn test_bail_out_flags_independent() {
            // Memory limit error with content-handler bail-out only: should NOT bail out.
            const MAX: usize = 100;
            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_memory_settings(
                        MemorySettings::new()
                            .with_max_allowed_memory_usage(MAX)
                            .with_preallocated_parsing_buffer_size(0)
                            .with_graceful_bail_out_on_memory_limit_exceeded(false),
                    )
                    .with_graceful_bail_out_on_content_handler_error(true)
                    .append_element_content_handler(element!("*", |_| Ok(()))),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let chunk_1 = format!("<img alt=\"{}", "l".repeat(MAX / 2));
            let chunk_2 = format!("{}\" />", "r".repeat(MAX / 2));
            rewriter.write(chunk_1.as_bytes()).unwrap();
            let err = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            assert!(matches!(err, RewritingError::MemoryLimitExceeded(_)));
            assert!(
                output.is_empty(),
                "content-handler flag must not enable memory bail-out, got {output:?}",
            );
        }

        // --- Bail-out handler tests ---
        //
        // The bail-out handler is invoked immediately before the raw flush of remaining
        // unparsed input. Handlers can append final bytes to the sink via
        // [`BailOut::append`] (`text_buffer`-style flushes in ROFL).
        //
        // The end()-path bail-out site is symmetric with the write() sites but is not
        // reachable through normal input: memory errors fire during write()'s parse, and
        // EOF-in-tag/attribute emits as text per HTML5 (so handlers don't fire from
        // `parse(_, true)`). Tested implicitly by sharing the same code path with the
        // write() sites.

        /// Verifies the hook runs and its output lands in the sink ahead of the raw flush,
        /// so callers see `[transformed prefix] + [hook output] + [raw remainder]`.
        #[test]
        fn test_bail_out_handler_emits_before_raw_flush() {
            const MAX: usize = 100;

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_memory_settings(
                        MemorySettings::new()
                            .with_max_allowed_memory_usage(MAX)
                            .with_preallocated_parsing_buffer_size(0)
                            .with_graceful_bail_out_on_memory_limit_exceeded(true),
                    )
                    .append_document_content_handler(doc_comments!(|c| {
                        c.set_text("TRANSFORMED").unwrap();
                        Ok(())
                    }))
                    .append_bail_out_handler(bail_out!(|_err, bail_out| {
                        bail_out.append("HOOK", ContentType::Text);
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            // chunk_1: a comment the handler transforms, plus an unfinished tag that gets
            // buffered. chunk_2: trying to append this to the buffer exceeds the limit, so
            // the Arena::append bail-out site fires.
            let chunk_1 = format!("<!--hello--><img alt=\"{}", "l".repeat(50));
            let chunk_2 = format!("{}\" />", "r".repeat(50));

            rewriter.write(chunk_1.as_bytes()).unwrap();
            let err = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            assert!(matches!(err, RewritingError::MemoryLimitExceeded(_)));

            let output_str = std::str::from_utf8(&output).unwrap();
            let transformed_idx = output_str
                .find("<!--TRANSFORMED-->")
                .expect("transformed comment must be present");
            let hook_idx = output_str
                .find("HOOK")
                .expect("hook output must be present");
            let raw_idx = output_str
                .find("<img alt=\"")
                .expect("raw unfinished tag must be present");

            assert!(
                transformed_idx < hook_idx,
                "transformed prefix must precede hook output, got {output_str:?}",
            );
            assert!(
                hook_idx < raw_idx,
                "hook output must precede raw flush, got {output_str:?}",
            );
        }

        /// The hook is invoked when graceful bail-out fires for a content-handler error.
        /// The error reference passed to the hook reflects the actual failure.
        #[test]
        fn test_bail_out_handler_on_content_handler_error() {
            let html = b"<a>first</a><stop>middle</stop>";
            let mut output = Vec::<u8>::new();
            let hook_called = Rc::new(Cell::new(false));
            let hook_called_clone = Rc::clone(&hook_called);

            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_graceful_bail_out_on_content_handler_error(true)
                    .append_element_content_handler(element!("stop", |_| Err(
                        "handler refused".into()
                    )))
                    .append_bail_out_handler(bail_out!(move |err, bail_out| {
                        assert!(
                            matches!(err, RewritingError::ContentHandlerError(_)),
                            "expected ContentHandlerError in hook, got {err}",
                        );
                        hook_called_clone.set(true);
                        bail_out.append("HOOK", ContentType::Text);
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let err = rewriter.write(html).unwrap_err();
            assert!(matches!(err, RewritingError::ContentHandlerError(_)));
            assert!(hook_called.get(), "bail-out hook must have been called");

            let output_str = std::str::from_utf8(&output).unwrap();
            assert!(
                output_str.contains("HOOK"),
                "hook output must appear in sink, got {output_str:?}",
            );
        }

        /// Multiple bail-out handlers fire in registration order. The sink receives their
        /// appended bytes in the same order.
        #[test]
        fn test_multiple_bail_out_handlers_fire_in_order() {
            const MAX: usize = 100;

            let mut output = Vec::<u8>::new();
            let call_order = Rc::new(Cell::new(String::new()));
            let order_a = Rc::clone(&call_order);
            let order_b = Rc::clone(&call_order);
            let order_c = Rc::clone(&call_order);

            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .with_memory_settings(
                        MemorySettings::new()
                            .with_max_allowed_memory_usage(MAX)
                            .with_preallocated_parsing_buffer_size(0)
                            .with_graceful_bail_out_on_memory_limit_exceeded(true),
                    )
                    // Element handler forces lex mode (default tag-scanner mode would
                    // consume unterminated attributes as text without buffering).
                    .append_element_content_handler(element!("*", |_| Ok(())))
                    .append_bail_out_handler(bail_out!(move |_err, b| {
                        let mut s = order_a.take();
                        s.push('A');
                        order_a.set(s);
                        b.append("A", ContentType::Text);
                    }))
                    .append_bail_out_handler(bail_out!(move |_err, b| {
                        let mut s = order_b.take();
                        s.push('B');
                        order_b.set(s);
                        b.append("B", ContentType::Text);
                    }))
                    .append_bail_out_handler(bail_out!(move |_err, b| {
                        let mut s = order_c.take();
                        s.push('C');
                        order_c.set(s);
                        b.append("C", ContentType::Text);
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let chunk_1 = format!("<img alt=\"{}", "l".repeat(MAX / 2));
            let chunk_2 = format!("{}\" />", "r".repeat(MAX / 2));
            rewriter.write(chunk_1.as_bytes()).unwrap();
            let _ = rewriter.write(chunk_2.as_bytes()).unwrap_err();

            assert_eq!(
                call_order.take(),
                "ABC",
                "handlers must fire in registration order"
            );

            let output_str = std::str::from_utf8(&output).unwrap();
            let a_idx = output_str.find('A').expect("A in sink");
            let b_idx = output_str.find('B').expect("B in sink");
            let c_idx = output_str.find('C').expect("C in sink");

            assert!(
                a_idx < b_idx && b_idx < c_idx,
                "appended bytes must appear in registration order, got {output_str:?}",
            );
        }

        /// On normal completion (no error), the bail-out hook is never invoked.
        #[test]
        fn test_bail_out_handler_not_invoked_on_normal_completion() {
            let hook_called = Rc::new(Cell::new(false));
            let hook_called_clone = Rc::clone(&hook_called);

            let mut output = Vec::<u8>::new();
            let mut rewriter = HtmlRewriter::new(
                Settings::new().append_bail_out_handler(bail_out!(move |_err, _b| {
                    hook_called_clone.set(true);
                })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            rewriter.write(b"<p>hello</p>").unwrap();
            rewriter.end().unwrap();

            assert!(
                !hook_called.get(),
                "bail-out hook must not fire on normal completion",
            );
        }

        /// When the graceful flag is off, an error still propagates but the bail-out hook
        /// is not invoked. The hook is gated by `should_bail_out_for`, just like the raw
        /// flush is.
        #[test]
        fn test_bail_out_handler_not_invoked_when_graceful_flag_disabled() {
            let hook_called = Rc::new(Cell::new(false));
            let hook_called_clone = Rc::clone(&hook_called);

            let mut output = Vec::<u8>::new();
            // No `with_graceful_bail_out_on_content_handler_error(true)` — flag stays off.
            let mut rewriter = HtmlRewriter::new(
                Settings::new()
                    .append_element_content_handler(element!("stop", |_| Err(
                        "handler refused".into()
                    )))
                    .append_bail_out_handler(bail_out!(move |_err, _b| {
                        hook_called_clone.set(true);
                    })),
                |c: &[u8]| output.extend_from_slice(c),
            );

            let err = rewriter
                .write(b"<a>first</a><stop>middle</stop>")
                .unwrap_err();

            assert!(matches!(err, RewritingError::ContentHandlerError(_)));
            assert!(
                !hook_called.get(),
                "bail-out hook must not fire when graceful flag is off",
            );
        }

        #[test]
        fn content_handler_error_propagation() {
            fn assert_err<'h>(
                element_handlers: ElementContentHandlers<'h>,
                document_handlers: DocumentContentHandlers<'h>,
                expected_err: &'static str,
            ) {
                use std::borrow::Cow;

                let mut rewriter = HtmlRewriter::new(
                    Settings::new()
                        .append_element_content_handler((
                            Cow::Owned("*".parse().unwrap()),
                            element_handlers,
                        ))
                        .append_document_content_handler(document_handlers),
                    |_: &[u8]| {},
                );

                let chunks = [
                    "<!--doc comment--> Doc text",
                    "<div><!--el comment-->El text</div>",
                ];

                let mut err = None;

                for chunk in &chunks {
                    match rewriter.write(chunk.as_bytes()) {
                        Ok(()) => (),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }

                if err.is_none() {
                    match rewriter.end() {
                        Ok(()) => (),
                        Err(e) => err = Some(e),
                    }
                }

                let err = format!("{}", err.expect("Error expected"));

                assert_eq!(err, expected_err);
            }

            assert_err(
                ElementContentHandlers::default(),
                doc_comments!(|_| Err("Error in doc comment handler".into())),
                "Error in doc comment handler",
            );

            assert_err(
                ElementContentHandlers::default(),
                doc_text!(|_| Err("Error in doc text handler".into())),
                "Error in doc text handler",
            );

            assert_err(
                ElementContentHandlers::default(),
                doc_text!(|_| Err("Error in doctype handler".into())),
                "Error in doctype handler",
            );

            assert_err(
                ElementContentHandlers::default()
                    .element(|_: &mut Element<'_, '_, _>| Err("Error in element handler".into())),
                DocumentContentHandlers::default(),
                "Error in element handler",
            );

            assert_err(
                ElementContentHandlers::default()
                    .comments(|_: &mut Comment<'_>| Err("Error in element comment handler".into())),
                DocumentContentHandlers::default(),
                "Error in element comment handler",
            );

            assert_err(
                ElementContentHandlers::default()
                    .text(|_: &mut TextChunk<'_>| Err("Error in element text handler".into())),
                DocumentContentHandlers::default(),
                "Error in element text handler",
            );
        }

        #[test]
        fn attribute_source_locations() {
            let html = r#"<div class="foo" id='bar' data-x=baz>"#;
            let locations = Arc::new(Mutex::new(Vec::new()));
            let locations_clone = Arc::clone(&locations);

            rewrite_str::<LocalHandlerTypes>(
                html,
                RewriteStrSettings::new().append_element_content_handler(element!(
                    "div",
                    move |el| {
                        for attr in el.attributes() {
                            let name_loc = attr.name_source_location();
                            let value_loc = attr.value_source_location();
                            locations_clone.lock().unwrap().push((
                                attr.name(),
                                attr.value(),
                                name_loc.map(|l| l.bytes()),
                                value_loc.map(|l| l.bytes()),
                            ));
                        }
                        Ok(())
                    }
                )),
            )
            .unwrap();

            let locs = locations.lock().unwrap();
            // class="foo"
            assert_eq!(locs[0].0, "class");
            assert_eq!(locs[0].1, "foo");
            assert_eq!(&html[locs[0].2.clone().unwrap()], "class");
            assert_eq!(&html[locs[0].3.clone().unwrap()], "foo");

            // id='bar'
            assert_eq!(locs[1].0, "id");
            assert_eq!(locs[1].1, "bar");
            assert_eq!(&html[locs[1].2.clone().unwrap()], "id");
            assert_eq!(&html[locs[1].3.clone().unwrap()], "bar");

            // data-x=baz (unquoted)
            assert_eq!(locs[2].0, "data-x");
            assert_eq!(locs[2].1, "baz");
            assert_eq!(&html[locs[2].2.clone().unwrap()], "data-x");
            assert_eq!(&html[locs[2].3.clone().unwrap()], "baz");
        }

        #[test]
        fn attribute_source_locations_none_for_programmatic_attributes() {
            rewrite_str::<LocalHandlerTypes>(
                "<div></div>",
                RewriteStrSettings::new().append_element_content_handler(element!("div", |el| {
                    el.set_attribute("added", "val").unwrap();
                    for attr in el.attributes() {
                        if attr.name() == "added" {
                            assert!(
                                attr.name_source_location().is_none(),
                                "programmatic attribute should have no name source location",
                            );
                            assert!(
                                attr.value_source_location().is_none(),
                                "programmatic attribute should have no value source location",
                            );
                        }
                    }
                    Ok(())
                })),
            )
            .unwrap();
        }
    }

    /// Content-handler suspension (see [`SuspensionRequest`]).
    mod suspension {
        use super::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        type TestSink = Box<dyn FnMut(&[u8])>;

        /// Drives `write(chunk)*` + `end_mut()` to completion, invoking
        /// `on_suspend(&mut rewriter)` after every suspension and then
        /// `resume()`-ing. Returns the output and the suspension count.
        fn drive<'h>(
            chunks: &[&str],
            settings: Settings<'h, '_>,
            mut on_suspend: impl FnMut(&mut HtmlRewriter<'h, TestSink>),
        ) -> (String, usize) {
            let out = Rc::new(RefCell::new(Vec::<u8>::new()));
            let out_in_sink = Rc::clone(&out);
            let sink: TestSink = Box::new(move |c: &[u8]| {
                out_in_sink.borrow_mut().extend_from_slice(c);
            });

            let mut rewriter = HtmlRewriter::new(settings, sink);
            let mut suspensions = 0;

            let mut pump = |rewriter: &mut HtmlRewriter<'h, TestSink>,
                            mut res: Result<(), RewritingError>| {
                loop {
                    match res {
                        Ok(()) => return,
                        Err(RewritingError::Suspended) => {
                            assert!(rewriter.is_suspended());
                            suspensions += 1;
                            on_suspend(rewriter);
                            res = rewriter.resume();
                        }
                        Err(e) => panic!("unexpected rewriting error: {e}"),
                    }
                }
            };

            for chunk in chunks {
                let res = rewriter.write(chunk.as_bytes());
                pump(&mut rewriter, res);
            }
            let res = rewriter.end_mut();
            pump(&mut rewriter, res);

            assert!(!rewriter.is_suspended());
            drop(rewriter);

            let out = Rc::try_unwrap(out).unwrap().into_inner();
            (String::from_utf8(out).unwrap(), suspensions)
        }

        const SUSPEND: fn() -> HandlerResult = || Err(SuspensionRequest.into());

        #[test]
        fn element_identity() {
            // A handler that only ever suspends must not change the output.
            let (out, n) = drive(
                &[r#"a<div id="x">b<span>c</span></div>d"#],
                Settings {
                    element_content_handlers: vec![element!("div, span", |_| SUSPEND())],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, r#"a<div id="x">b<span>c</span></div>d"#);
            assert_eq!(n, 2);
        }

        #[test]
        fn element_mutations_before_and_after_suspension() {
            let (out, n) = drive(
                &["<div>content</div><div>two</div>"],
                Settings {
                    element_content_handlers: vec![element!("div", |el| {
                        // Mutations made *before* suspending must survive it.
                        el.set_attribute("pre", "1")?;
                        el.before("[", ContentType::Text);
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |rewriter| {
                    // Mutations made *during* the suspension, through the
                    // parked (heap-allocated) element.
                    let el = rewriter.suspended_element().unwrap();
                    el.set_attribute("post", "2").unwrap();
                    el.set_inner_content("REPLACED", ContentType::Text);
                },
            );
            assert_eq!(
                out,
                r#"[<div pre="1" post="2">REPLACED</div>[<div pre="1" post="2">REPLACED</div>"#
            );
            assert_eq!(n, 2);
        }

        #[test]
        fn later_element_handlers_run_after_resume() {
            let order = Rc::new(RefCell::new(Vec::new()));
            let (o1, o2, o3) = (order.clone(), order.clone(), order.clone());
            let (out, n) = drive(
                &["<div></div>"],
                Settings {
                    element_content_handlers: vec![
                        element!("div", move |el| {
                            o1.borrow_mut().push("a");
                            el.set_attribute("a", "")?;
                            SUSPEND()
                        }),
                        element!("div", move |el| {
                            o2.borrow_mut().push("b");
                            el.set_attribute("b", "")?;
                            SUSPEND()
                        }),
                        element!("div", move |el| {
                            o3.borrow_mut().push("c");
                            el.set_attribute("c", "")?;
                            Ok(())
                        }),
                    ],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(*order.borrow(), ["a", "b", "c"]);
            assert_eq!(out, r#"<div a="" b="" c=""></div>"#);
            assert_eq!(n, 2);
        }

        #[test]
        fn remove_across_suspension() {
            // `el.remove()` affects the parser's emission gating through the
            // `handle_tag` epilogue, which the suspension skips and the
            // resume has to replay.
            let (out, n) = drive(
                &["a<div>gone<span>too</span></div>b"],
                Settings {
                    element_content_handlers: vec![element!("div", |el| {
                        el.remove();
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, "ab");
            assert_eq!(n, 1);
        }

        #[test]
        fn remove_during_suspension() {
            // Same, but `remove()` is called on the parked element.
            let (out, n) = drive(
                &["a<div>gone<span>too</span></div>b"],
                Settings {
                    element_content_handlers: vec![element!("div", |_| SUSPEND())],
                    ..Settings::new()
                },
                |rewriter| rewriter.suspended_element().unwrap().remove(),
            );
            assert_eq!(out, "ab");
            assert_eq!(n, 1);
        }

        #[test]
        fn set_tag_name_and_end_tag_handler_across_suspension() {
            let (out, n) = drive(
                &["<div>x</div>"],
                Settings {
                    element_content_handlers: vec![element!("div", |el: &mut Element<'_, '_>| {
                        el.set_tag_name("section").unwrap();
                        el.end_tag_handlers().unwrap().push(Box::new(|end| {
                            end.before("!", ContentType::Text);
                            Ok(())
                        }));
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, "<section>x!</section>");
            assert_eq!(n, 1);
        }

        #[test]
        fn end_tag_handler_suspension() {
            let (out, n) = drive(
                &["<div>x</div>y"],
                Settings {
                    element_content_handlers: vec![element!("div", |el: &mut Element<'_, '_>| {
                        el.end_tag_handlers().unwrap().push(Box::new(|_| SUSPEND()));
                        Ok(())
                    })],
                    ..Settings::new()
                },
                |rewriter| {
                    rewriter
                        .suspended_end_tag()
                        .unwrap()
                        .after("#", ContentType::Text);
                },
            );
            assert_eq!(out, "<div>x</div>#y");
            assert_eq!(n, 1);
        }

        #[test]
        fn text_suspension() {
            // Suspends on every text chunk, including the empty
            // `last_in_text_node` one fired just before the closing tag.
            let seen = Rc::new(RefCell::new(Vec::new()));
            let seen2 = seen.clone();
            let (out, n) = drive(
                &["<div>hello</div>"],
                Settings {
                    element_content_handlers: vec![text!("div", move |t| {
                        seen2
                            .borrow_mut()
                            .push((t.as_str().to_owned(), t.last_in_text_node()));
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, "<div>hello</div>");
            assert_eq!(
                *seen.borrow(),
                [("hello".to_owned(), false), (String::new(), true)]
            );
            assert_eq!(n, 2);
        }

        #[test]
        fn text_suspension_replace_during() {
            let (out, n) = drive(
                &["<div>hello</div>"],
                Settings {
                    element_content_handlers: vec![text!("div", |t| {
                        if t.last_in_text_node() {
                            Ok(())
                        } else {
                            SUSPEND()
                        }
                    })],
                    ..Settings::new()
                },
                |rewriter| {
                    let chunk = rewriter.suspended_text_chunk().unwrap();
                    assert_eq!(chunk.as_str(), "hello");
                    chunk.replace("goodbye", ContentType::Text);
                },
            );
            assert_eq!(out, "<div>goodbye</div>");
            assert_eq!(n, 1);
        }

        #[test]
        fn last_text_chunk_suspension_does_not_drop_the_following_element() {
            // The `last_in_text_node` chunk is flushed from inside the
            // lexer action that is about to emit the *next* lexeme.
            // Suspending there must not lose that lexeme: it gets re-lexed
            // from the suspension bookmark on resume.
            let (out, n) = drive(
                &["<div>text<span>inner</span>tail<!--c--></div>"],
                Settings {
                    element_content_handlers: vec![
                        (
                            Cow::Owned("div".parse().unwrap()),
                            ElementContentHandlers::default().text(|t: &mut TextChunk<'_>| {
                                if t.last_in_text_node() {
                                    SUSPEND()
                                } else {
                                    Ok(())
                                }
                            }),
                        ),
                        element!("span", |el| {
                            el.set_attribute("hit", "")?;
                            Ok(())
                        }),
                        comments!("div", |c| {
                            c.set_text("seen").unwrap();
                            Ok(())
                        }),
                    ],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(
                out,
                r#"<div>text<span hit="">inner</span>tail<!--seen--></div>"#
            );
            // `<span>`, `</span>`, and `<!--c-->` each end a text node
            // (there's no text between `-->` and `</div>`, so that flush
            // is a no-op).
            assert_eq!(n, 3);
        }

        #[test]
        fn comment_suspension() {
            let (out, n) = drive(
                &["<div><!--a--></div><!--b-->"],
                Settings {
                    element_content_handlers: vec![comments!("div", |_| SUSPEND())],
                    document_content_handlers: vec![doc_comments!(|_| SUSPEND())],
                    ..Settings::new()
                },
                |rewriter| {
                    let comment = rewriter.suspended_comment().unwrap();
                    let text = comment.text();
                    comment.set_text(&format!("{text}{text}")).unwrap();
                },
            );
            // `<!--a-->` is matched by both the element and the document
            // handler, so it suspends (and gets doubled) twice.
            assert_eq!(out, "<div><!--aaaa--></div><!--bb-->");
            assert_eq!(n, 3);
        }

        #[test]
        fn doctype_suspension() {
            let (out, n) = drive(
                &["<!DOCTYPE html><p>x</p>"],
                Settings {
                    document_content_handlers: vec![doctype!(|_| SUSPEND())],
                    ..Settings::new()
                },
                |rewriter| {
                    let doctype = rewriter.suspended_doctype().unwrap();
                    assert_eq!(doctype.name(), Some("html".into()));
                },
            );
            assert_eq!(out, "<!DOCTYPE html><p>x</p>");
            assert_eq!(n, 1);
        }

        #[test]
        fn document_end_suspension() {
            let (out, n) = drive(
                &["<div></div>"],
                Settings {
                    document_content_handlers: vec![end!(|end| {
                        end.append("<early>", ContentType::Html);
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |rewriter| {
                    rewriter
                        .suspended_document_end()
                        .unwrap()
                        .append("<late>", ContentType::Html);
                },
            );
            assert_eq!(out, "<div></div><early><late>");
            assert_eq!(n, 1);
        }

        #[test]
        fn document_end_handlers_queued_behind_a_suspension_still_run() {
            // Document-end handlers run last-registered first. The ones that
            // have not run yet when a handler suspends must survive until
            // the resume.
            let (out, n) = drive(
                &["<div></div>"],
                Settings {
                    document_content_handlers: vec![
                        end!(|end| {
                            end.append("<first>", ContentType::Html);
                            Ok(())
                        }),
                        end!(|end| {
                            end.append("<second>", ContentType::Html);
                            SUSPEND()
                        }),
                    ],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, "<div></div><second><first>");
            assert_eq!(n, 1);
        }

        #[test]
        fn script_content_model_survives_suspension() {
            // `<b>` inside `<script>` must stay raw text after the resume,
            // i.e. the bookmark restores the ScriptData text type the
            // tree-builder feedback set before the handler ran.
            let (out, n) = drive(
                &["<script>a<b>c</script><b>d</b>"],
                Settings {
                    element_content_handlers: vec![element!("script, b", |el| {
                        el.set_attribute("hit", "")?;
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |_| {},
            );
            // Only `<script>` and the *real* `<b>` match; the one inside the
            // script is raw text.
            assert_eq!(out, r#"<script hit="">a<b>c</script><b hit="">d</b>"#);
            assert_eq!(n, 2);
        }

        #[test]
        fn multi_chunk_input() {
            for chunk_size in [1, 2, 3, 7] {
                let html = r#"pre<div id="a">in<span>ner</span></div><!--c-->post"#;
                let chunks: Vec<String> = html
                    .as_bytes()
                    .chunks(chunk_size)
                    .map(|c| String::from_utf8(c.to_vec()).unwrap())
                    .collect();
                let chunks: Vec<&str> = chunks.iter().map(String::as_str).collect();

                let (out, n) = drive(
                    &chunks,
                    Settings {
                        element_content_handlers: vec![element!("div, span", |el| {
                            el.set_attribute("hit", "")?;
                            SUSPEND()
                        })],
                        document_content_handlers: vec![doc_comments!(|_| SUSPEND())],
                        ..Settings::new()
                    },
                    |_| {},
                );
                assert_eq!(
                    out, r#"pre<div id="a" hit="">in<span hit="">ner</span></div><!--c-->post"#,
                    "chunk_size={chunk_size}"
                );
                assert_eq!(n, 3, "chunk_size={chunk_size}");
            }
        }

        #[test]
        fn suspension_does_not_poison() {
            let mut rewriter = HtmlRewriter::new(
                Settings {
                    element_content_handlers: vec![element!("div", |_| SUSPEND())],
                    encoding: AsciiCompatibleEncoding::utf_8(),
                    ..Settings::new()
                },
                |_: &[u8]| {},
            );

            assert!(matches!(
                rewriter.write(b"<div>"),
                Err(RewritingError::Suspended)
            ));
            // A poisoned rewriter would panic here.
            rewriter.resume().unwrap();
            rewriter.end_mut().unwrap();
        }

        #[test]
        fn real_handler_error_still_poisons() {
            let mut rewriter = HtmlRewriter::new(
                Settings {
                    element_content_handlers: vec![element!("div", |_| Err("boom".into()))],
                    encoding: AsciiCompatibleEncoding::utf_8(),
                    ..Settings::new()
                },
                |_: &[u8]| {},
            );

            assert!(matches!(
                rewriter.write(b"<div>"),
                Err(RewritingError::ContentHandlerError(_))
            ));
            assert!(!rewriter.is_suspended());
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = rewriter.write(b"x");
                }))
                .is_err()
            );
        }

        /// Records the order handlers fire in, plus the serialized output.
        fn eof_order(input: &str) -> (Vec<&'static str>, String) {
            let order = Rc::new(RefCell::new(Vec::new()));
            let (o_text, o_comment, o_doctype) = (order.clone(), order.clone(), order.clone());
            let (out, _) = drive(
                &[input],
                Settings {
                    document_content_handlers: vec![
                        doc_text!(move |t| {
                            if t.last_in_text_node() {
                                o_text.borrow_mut().push("text-last");
                            }
                            Ok(())
                        }),
                        doc_comments!(move |_| {
                            o_comment.borrow_mut().push("comment");
                            Ok(())
                        }),
                        doctype!(move |_| {
                            o_doctype.borrow_mut().push("doctype");
                            Ok(())
                        }),
                    ],
                    ..Settings::new()
                },
                |_| {},
            );
            let order = order.borrow().clone();
            (order, out)
        }

        // `emit_current_token_and_eof` must flush the pending last text chunk
        // before the comment/doctype lexeme it builds, exactly like the
        // non-EOF `emit_current_token` does. Otherwise an input that ends
        // inside a comment (a truncated upstream body) dispatches the comment
        // first, inverting both handler order and output byte order.
        #[test]
        fn pending_text_flushes_before_unterminated_comment_at_eof() {
            let (order, out) = eof_order("hello<!-- unterminated");
            assert_eq!(order, ["text-last", "comment"]);
            assert_eq!(out, "hello<!-- unterminated");
        }

        #[test]
        fn pending_text_flushes_before_unterminated_doctype_at_eof() {
            let (order, out) = eof_order("hello<!doctype html");
            assert_eq!(order, ["text-last", "doctype"]);
            assert_eq!(out, "hello<!doctype html");
        }

        // The same hoist, on the `emit_raw_without_token_and_eof` path: an
        // input that ends inside an unterminated tag.
        #[test]
        fn pending_text_flushes_before_unterminated_tag_at_eof() {
            let (order, out) = eof_order("hello<div attr");
            assert_eq!(order, ["text-last"]);
            assert_eq!(out, "hello<div attr");
        }

        // `resume_dispatch` step 2 re-serializes the parked token, but only
        // when emission is enabled. A handler suspending inside content an
        // outer handler removed must not resurrect that content.
        #[test]
        fn suspension_inside_removed_content_emits_nothing() {
            let (out, n) = drive(
                &["a<div>b<span>c</span>d</div>e"],
                Settings {
                    element_content_handlers: vec![
                        element!("div", |el| {
                            el.remove();
                            Ok(())
                        }),
                        // Runs against content that is being removed.
                        element!("span", |_| SUSPEND()),
                    ],
                    document_content_handlers: vec![doc_text!(|_| SUSPEND())],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, "ae");
            assert!(n > 0, "the handlers must actually have suspended");
        }

        // `emit_raw_without_token`'s flush hoist: `<![CDATA[` in foreign
        // content is the only lexeme that reaches it.
        #[test]
        fn text_suspension_around_cdata() {
            let chunks = Rc::new(RefCell::new(Vec::new()));
            let c = chunks.clone();
            let (out, n) = drive(
                &["<svg><foo>a<![CDATA[b]]>c</foo></svg>"],
                Settings {
                    document_content_handlers: vec![doc_text!(move |t| {
                        c.borrow_mut().push(t.as_str().to_owned());
                        SUSPEND()
                    })],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(out, "<svg><foo>a<![CDATA[b]]>c</foo></svg>");
            assert!(n > 0);
            assert!(
                chunks.borrow().iter().any(|t| t == "a"),
                "expected a text chunk 'a' before the CDATA, got {:?}",
                chunks.borrow()
            );
        }

        // A text handler that suspends on the last chunk, flushed from inside
        // the composite EOF action: the resume must still emit the comment.
        #[test]
        fn text_suspension_at_unterminated_comment_eof() {
            let order = Rc::new(RefCell::new(Vec::new()));
            let (o_text, o_comment) = (order.clone(), order.clone());
            let (out, n) = drive(
                &["hello<!-- unterminated"],
                Settings {
                    document_content_handlers: vec![
                        doc_text!(move |t| {
                            if t.last_in_text_node() {
                                o_text.borrow_mut().push("text-last");
                                return SUSPEND();
                            }
                            Ok(())
                        }),
                        doc_comments!(move |_| {
                            o_comment.borrow_mut().push("comment");
                            Ok(())
                        }),
                    ],
                    ..Settings::new()
                },
                |_| {},
            );
            assert_eq!(*order.borrow(), ["text-last", "comment"]);
            assert_eq!(out, "hello<!-- unterminated");
            assert_eq!(n, 1);
        }

        // The tree builder simulator holds the namespace stack, the CDATA
        // permission and a record for each HTML element inside an SVG or
        // MathML integration point. Its feedback for a tag must apply once.
        // A text or comment handler that suspends in the flush before a tag
        // makes the lexer lex that tag again, and an element or end tag
        // handler can suspend on the tag itself.
        #[test]
        fn namespace_tracking_across_suspension() {
            const HTML: &str = "http://www.w3.org/1999/xhtml";
            const SVG: &str = "http://www.w3.org/2000/svg";
            const MATHML: &str = "http://www.w3.org/1998/Math/MathML";

            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Also {
                Nothing,
                ElementText,
                DocumentText,
                DocumentComments,
            }

            // A start tag with its namespace, or an end tag that ran its handler.
            type Events = Vec<(String, &'static str)>;

            fn run(input: &str, chunk_size: usize, also: Also, suspend: bool) -> (Events, String) {
                let events = Rc::new(RefCell::new(Events::new()));
                let calls = Rc::new(Cell::new(0));
                let (in_element, in_end_tag) = (Rc::clone(&events), Rc::clone(&events));
                let (element_calls, other_calls) = (Rc::clone(&calls), Rc::clone(&calls));
                let finish = move |calls: &Cell<usize>| {
                    calls.set(calls.get() + 1);
                    if suspend { SUSPEND() } else { Ok(()) }
                };
                let mut settings = Settings {
                    element_content_handlers: vec![element!("*", move |el: &mut Element<
                        '_,
                        '_,
                    >| {
                        in_element
                            .borrow_mut()
                            .push((el.tag_name(), el.namespace_uri()));

                        if let Some(handlers) = el.end_tag_handlers() {
                            let (events, calls) =
                                (Rc::clone(&in_end_tag), Rc::clone(&element_calls));

                            handlers.push(Box::new(move |end: &mut EndTag<'_>| {
                                events.borrow_mut().push((format!("/{}", end.name()), ""));
                                finish(&calls)
                            }));
                        }
                        finish(&element_calls)
                    })],
                    ..Settings::new()
                };

                match also {
                    Also::Nothing => {}
                    Also::ElementText => settings
                        .element_content_handlers
                        .push(text!("*", move |_| finish(&other_calls))),
                    Also::DocumentText => settings
                        .document_content_handlers
                        .push(doc_text!(move |_| finish(&other_calls))),
                    Also::DocumentComments => settings
                        .document_content_handlers
                        .push(doc_comments!(move |_| finish(&other_calls))),
                }

                let chunks: Vec<&str> = input
                    .as_bytes()
                    .chunks(chunk_size)
                    .map(|chunk| std::str::from_utf8(chunk).unwrap())
                    .collect();
                let (out, suspensions) = drive(&chunks, settings, |_| {});

                assert_eq!(
                    suspensions,
                    if suspend { calls.get() } else { 0 },
                    "each handler call suspends once: {input}"
                );

                (events.take(), out)
            }

            let mut suspended_runs_with_other_handlers = 0;

            for (input, expected) in [
                (
                    r#"<svg/><script>var s = "<a href='x'>";</script>"#,
                    vec![("svg", SVG), ("script", HTML)],
                ),
                (
                    "<svg><svg/><g></g><svg></svg><g></g></svg><style><a></style>",
                    vec![
                        ("svg", SVG),
                        ("svg", SVG),
                        ("g", SVG),
                        ("svg", SVG),
                        ("g", SVG),
                        ("style", HTML),
                    ],
                ),
                (
                    r#"<svg><svg><div><script>var s = "<a href='x'>";</script></div><p></p>"#,
                    vec![
                        ("svg", SVG),
                        ("svg", SVG),
                        ("div", HTML),
                        ("script", HTML),
                        ("p", HTML),
                    ],
                ),
                (
                    concat!(
                        "<svg><desc><div><desc></desc></div><title>t</title>",
                        r#"<script>var s = "<a href='x'>";</script></desc><g></g></svg><p></p>"#,
                    ),
                    vec![
                        ("svg", SVG),
                        ("desc", SVG),
                        ("div", HTML),
                        ("desc", HTML),
                        ("title", HTML),
                        ("script", HTML),
                        ("g", SVG),
                        ("p", HTML),
                    ],
                ),
                (
                    "<math><mi><span></span><b><i></i></b></mi><mrow></mrow></math><p></p>",
                    vec![
                        ("math", MATHML),
                        ("mi", MATHML),
                        ("span", HTML),
                        ("b", HTML),
                        ("i", HTML),
                        ("mrow", MATHML),
                        ("p", HTML),
                    ],
                ),
                (
                    "<p></p><svg onload=x><title>t</title><foreignObject></foreignObject></svg>",
                    vec![
                        ("p", HTML),
                        ("svg", SVG),
                        ("title", SVG),
                        ("foreignobject", SVG),
                    ],
                ),
                // `<![CDATA[` starts a section in SVG and a comment that ends at `>` in HTML.
                (
                    concat!(
                        "<svg><![CDATA[><a>]]><g><!--c--><![CDATA[><a>]]></g></svg>",
                        "<![CDATA[><b></b>]]><!--c--><p></p>"
                    ),
                    vec![("svg", SVG), ("g", SVG), ("b", HTML), ("p", HTML)],
                ),
            ] {
                let expected: Events = expected
                    .into_iter()
                    .map(|(name, namespace)| (name.to_owned(), namespace))
                    .collect();

                // Text before one tag only: a second application of the
                // feedback for that tag has no second application for its
                // counterpart to hide it.
                let with_text_before_one_tag = input
                    .match_indices('<')
                    .map(|(position, _)| format!("{}x{}", &input[..position], &input[position..]));

                for input in std::iter::once(input.to_owned()).chain(with_text_before_one_tag) {
                    let (reference, _) = run(&input, input.len(), Also::Nothing, false);
                    let start_tags: Events = reference
                        .iter()
                        .filter(|(name, _)| !name.starts_with('/'))
                        .cloned()
                        .collect();

                    assert_eq!(start_tags, expected, "{input}");

                    for also in [
                        Also::Nothing,
                        Also::ElementText,
                        Also::DocumentText,
                        Also::DocumentComments,
                    ] {
                        for chunk_size in [1, 2, 3, 7, input.len()] {
                            for suspend in [false, true] {
                                let (events, out) = run(&input, chunk_size, also, suspend);

                                assert_eq!(
                                    events, reference,
                                    "{input}: {also:?}, chunk_size={chunk_size}, suspend={suspend}"
                                );
                                assert_eq!(
                                    out, input,
                                    "{input}: {also:?}, chunk_size={chunk_size}, suspend={suspend}"
                                );
                                if suspend && also != Also::Nothing {
                                    suspended_runs_with_other_handlers += 1;
                                }
                            }
                        }
                    }
                }
            }

            assert!(suspended_runs_with_other_handlers > 0);
        }
    }
}
