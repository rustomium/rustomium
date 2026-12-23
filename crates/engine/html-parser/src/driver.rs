//! Wires the tokenizer to the tree builder.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#overview-of-the-parsing-model>

use crate::tokenizer::{HeldInput, Position, RunOutcome, Tokenizer};
use crate::tree_builder::{FragmentContext, TreeBuilder, TreeBuilderOptions, TreeSink};

/// An HTML parser: a [`Tokenizer`] feeding a [`TreeBuilder`].
///
/// Input can be pushed incrementally with [`HtmlParser::feed`]; the parser
/// processes everything that can be tokenized so far. With
/// [`TreeBuilderOptions::pause_on_scripts`] it returns
/// [`RunOutcome::Paused`] after each `</script>`; call
/// [`HtmlParser::resume`] to continue.
#[derive(Debug)]
pub struct HtmlParser<S: TreeSink> {
    tokenizer: Tokenizer,
    builder: TreeBuilder<S>,
}

impl<S: TreeSink> HtmlParser<S> {
    /// A parser for a whole document.
    pub fn for_document(sink: S, opts: TreeBuilderOptions) -> Self {
        Self {
            tokenizer: Tokenizer::new(),
            builder: TreeBuilder::new(sink, opts),
        }
    }

    /// A parser for the HTML fragment parsing algorithm. The parsed nodes
    /// become children of the root `html` element that the builder appends
    /// to the sink's document ([`TreeBuilder::root_element`]).
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#html-fragment-parsing-algorithm>
    pub fn for_fragment(
        sink: S,
        context: FragmentContext<S::Handle>,
        opts: TreeBuilderOptions,
    ) -> Self {
        let (builder, state) = TreeBuilder::new_fragment(sink, context, opts);
        let mut tokenizer = Tokenizer::new();
        tokenizer.set_state(state);
        Self { tokenizer, builder }
    }

    /// Pushes a chunk of input and processes as much as possible.
    pub fn feed(&mut self, chunk: &str) -> RunOutcome {
        self.tokenizer.feed(chunk);
        self.resume()
    }

    /// Appends a chunk of input without processing it.
    pub fn push(&mut self, chunk: &str) {
        self.tokenizer.feed(chunk);
    }

    /// Continues processing buffered input (e.g. after a pause).
    pub fn resume(&mut self) -> RunOutcome {
        self.tokenizer.run(&mut self.builder)
    }

    /// Signals the end of the input and processes as much as possible.
    pub fn end(&mut self) -> RunOutcome {
        self.tokenizer.end();
        self.resume()
    }

    /// Sets aside the unconsumed input (when a parser-inserted script
    /// starts running): input fed until [`HtmlParser::release`] goes at the
    /// insertion point, before the held input. Calls nest.
    pub fn hold(&mut self) -> HeldInput {
        self.tokenizer.hold()
    }

    /// Puts back input set aside by [`HtmlParser::hold`].
    pub fn release(&mut self, held: HeldInput) {
        self.tokenizer.release(held);
    }

    /// Inserts `text` at the insertion point (only meaningful while input
    /// is held) and processes it until it is consumed or a script pauses
    /// the parser.
    pub fn write(&mut self, text: &str) -> RunOutcome {
        self.tokenizer.feed(text);
        self.resume()
    }

    /// The position of the text of the last `<script>`.
    pub fn script_start(&self) -> Position {
        self.tokenizer.script_start()
    }

    /// Whether the end-of-file token was processed.
    pub fn is_finished(&self) -> bool {
        self.tokenizer.is_finished()
    }

    /// The tree builder.
    pub fn builder(&self) -> &TreeBuilder<S> {
        &self.builder
    }

    /// The tree builder, mutably.
    pub fn builder_mut(&mut self) -> &mut TreeBuilder<S> {
        &mut self.builder
    }

    /// Ends the input, runs to completion (ignoring pauses) and returns the sink.
    pub fn finish(mut self) -> S {
        self.tokenizer.end();
        while self.resume() != RunOutcome::Finished {
            let _ = self.builder.take_pending_script();
        }
        self.builder.into_sink()
    }
}

/// Parses `input` as a complete document into `sink`.
pub fn parse_document<S: TreeSink>(sink: S, input: &str, opts: TreeBuilderOptions) -> S {
    let mut parser = HtmlParser::for_document(sink, opts);
    parser.feed(input);
    parser.finish()
}

/// Runs the HTML fragment parsing algorithm for `input` with `context`.
/// The result is the children of the root `html` element the builder
/// appended to the sink's document.
pub fn parse_fragment<S: TreeSink>(
    sink: S,
    context: FragmentContext<S::Handle>,
    input: &str,
    opts: TreeBuilderOptions,
) -> S {
    let mut parser = HtmlParser::for_fragment(sink, context, opts);
    parser.feed(input);
    parser.finish()
}
