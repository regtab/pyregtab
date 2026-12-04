//! Port of `ru.icc.regtab.atp.match` + `AtpMatcher`:
//! backtracking syntactic matching and semantic layer construction.

use crate::semantics::{ActionInst, ActionTemplate, CandidateScope, CellItem, CtxItem, ItemId, OpInst, ProviderInst, SemanticsCore};
use crate::spec::*;
use crate::syntax::SyntaxCore;
use crate::util::{CoreErr, CoreResult, Text, split_literal};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

// ---------------------------------------------------------------- match state

#[derive(Default)]
struct MatchState {
    pairs: Vec<(Arc<CellPattern>, (usize, usize))>,
    subtables: Vec<(usize, usize)>,      // (row_start, row_end)
    subrows: Vec<(usize, usize, usize)>, // (row, col_start, col_end)
    cells: Vec<(usize, usize)>,          // reusable row-coordinate scratch space
}

#[derive(Clone, Copy)]
struct Snapshot {
    pairs: usize,
    subtables: usize,
    subrows: usize,
}

impl MatchState {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            pairs: self.pairs.len(),
            subtables: self.subtables.len(),
            subrows: self.subrows.len(),
        }
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.pairs.truncate(snapshot.pairs);
        self.subtables.truncate(snapshot.subtables);
        self.subrows.truncate(snapshot.subrows);
    }

    fn to_syntax_match(&self) -> SyntaxMatch {
        SyntaxMatch {
            pairs: self.pairs.clone(),
            subtables: self.subtables.clone(),
            subrows: self.subrows.clone(),
        }
    }

    fn into_syntax_match(self) -> SyntaxMatch {
        SyntaxMatch {
            pairs: self.pairs,
            subtables: self.subtables,
            subrows: self.subrows,
        }
    }
}

type SharedState<'a> = &'a RefCell<MatchState>;
type SearchResult = CoreResult<usize>;

enum SearchIter<'a> {
    Once(Option<SearchResult>),
    Boxed(Box<dyn Iterator<Item = SearchResult> + 'a>),
}

impl<'a> SearchIter<'a> {
    fn once(result: SearchResult) -> Self {
        Self::Once(Some(result))
    }

    fn empty() -> Self {
        Self::Once(None)
    }

    fn boxed(iter: impl Iterator<Item = SearchResult> + 'a) -> Self {
        Self::Boxed(Box::new(iter))
    }
}

impl Iterator for SearchIter<'_> {
    type Item = SearchResult;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Once(result) => result.take(),
            Self::Boxed(iter) => iter.next(),
        }
    }
}

// ---------------------------------------------------------------- generic algorithm

struct RepeatFrame<'a> {
    position: usize,
    count: i64,
    state: Snapshot,  // before this dispatch, for the shorter-repetition fallback
    resume: Snapshot, // after its latest candidate, for the next internal alternative
    dispatch: SearchIter<'a>,
}

/// Lazy `RepeatAll`: longer repetitions and their internal alternatives come
/// first. The explicit frame stack keeps long input repetitions off the call stack.
struct RepeatAll<'a, P, D> {
    pattern: &'a P,
    dispatch: D,
    state: SharedState<'a>,
    min: i64,
    max: i64,
    frames: Vec<RepeatFrame<'a>>,
    pending: Option<usize>,
    done: bool,
}

impl<'a, P, D> RepeatAll<'a, P, D>
where
    D: Fn(&'a P, usize, SharedState<'a>) -> SearchIter<'a> + Clone + 'a,
{
    fn new(
        pattern: &'a P,
        position: usize,
        quantifier: Quantifier,
        state: SharedState<'a>,
        dispatch: D,
    ) -> Self {
        let max = quantifier.max();
        let (pending, frames) = if max == 0 {
            (Some(position), Vec::new())
        } else {
            let snapshot = state.borrow().snapshot();
            let dispatched = dispatch(pattern, position, state);
            let resume = state.borrow().snapshot();
            (
                None,
                vec![RepeatFrame {
                    position,
                    count: 0,
                    state: snapshot,
                    resume,
                    dispatch: dispatched,
                }],
            )
        };
        Self {
            pattern,
            dispatch,
            state,
            min: quantifier.min(),
            max,
            frames,
            pending,
            done: false,
        }
    }
}

impl<'a, P, D> Iterator for RepeatAll<'a, P, D>
where
    D: Fn(&'a P, usize, SharedState<'a>) -> SearchIter<'a> + Clone + 'a,
{
    type Item = SearchResult;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if let Some(position) = self.pending.take() {
            self.done = true;
            return Some(Ok(position));
        }
        loop {
            let Some(frame) = self.frames.last_mut() else {
                self.done = true;
                return None;
            };
            self.state.borrow_mut().restore(frame.resume);
            match frame.dispatch.next() {
                Some(Ok(next)) => {
                    frame.resume = self.state.borrow().snapshot();
                    if next == frame.position {
                        // One empty iteration satisfies the remaining lower bound
                        // and is never used to start another repetition.
                        return Some(Ok(next));
                    }
                    let count = frame.count + 1;
                    if count < self.max {
                        let snapshot = self.state.borrow().snapshot();
                        let dispatched = (self.dispatch)(self.pattern, next, self.state);
                        let resume = self.state.borrow().snapshot();
                        self.frames.push(RepeatFrame {
                            position: next,
                            count,
                            state: snapshot,
                            resume,
                            dispatch: dispatched,
                        });
                    } else {
                        return Some(Ok(next));
                    }
                }
                Some(Err(e)) => {
                    self.done = true;
                    return Some(Err(e));
                }
                None => {
                    let frame = self.frames.pop().expect("active repeat frame");
                    self.state.borrow_mut().restore(frame.state);
                    if frame.count >= self.min {
                        return Some(Ok(frame.position));
                    }
                }
            }
        }
    }
}

/// Lazy `MatchAll` over a pattern suffix. Each repetition state is continued
/// through the complete remaining suffix before the next alternative is resumed.
struct MatchSequence<'a, P, D, Q> {
    rest_patterns: &'a [P],
    repeat: RepeatAll<'a, P, D>,
    quantifier_of: Q,
    dispatch: D,
    rest: Option<SearchIter<'a>>,
    done: bool,
}

impl<'a, P, D, Q> Iterator for MatchSequence<'a, P, D, Q>
where
    D: Fn(&'a P, usize, SharedState<'a>) -> SearchIter<'a> + Clone + 'a,
    Q: Fn(&P) -> Quantifier + Clone + 'a,
{
    type Item = SearchResult;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            if let Some(rest) = &mut self.rest {
                match rest.next() {
                    Some(Ok(state)) => return Some(Ok(state)),
                    Some(Err(e)) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                    None => self.rest = None,
                }
            }
            match self.repeat.next() {
                Some(Ok(next)) => {
                    self.rest = Some(match_patterns(
                        self.rest_patterns,
                        next,
                        self.repeat.state,
                        self.quantifier_of.clone(),
                        self.dispatch.clone(),
                    ));
                }
                Some(Err(e)) => {
                    self.done = true;
                    return Some(Err(e));
                }
                None => {
                    self.done = true;
                    return None;
                }
            }
        }
    }
}

fn match_patterns<'a, P, D, Q>(
    patterns: &'a [P],
    element_index: usize,
    state: SharedState<'a>,
    quantifier_of: Q,
    dispatch: D,
) -> SearchIter<'a>
where
    D: Fn(&'a P, usize, SharedState<'a>) -> SearchIter<'a> + Clone + 'a,
    Q: Fn(&P) -> Quantifier + Clone + 'a,
{
    let Some((pattern, rest_patterns)) = patterns.split_first() else {
        return SearchIter::once(Ok(element_index));
    };
    let repeat = RepeatAll::new(
        pattern,
        element_index,
        quantifier_of(pattern),
        state,
        dispatch.clone(),
    );
    SearchIter::boxed(MatchSequence {
        rest_patterns,
        repeat,
        quantifier_of,
        dispatch,
        rest: None,
        done: false,
    })
}

// ---------------------------------------------------------------- condition helpers

fn row_satisfies(
    syntax: &SyntaxCore,
    env: &EvalEnv,
    row: usize,
    cond: Option<&CellPredicate>,
) -> CoreResult<bool> {
    let Some(cond) = cond else { return Ok(true) };
    for (r, c) in syntax.cells_of_row(row) {
        if !cond.test(syntax.cell(r, c), (r, c), env)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn rows_satisfy(
    syntax: &SyntaxCore,
    env: &EvalEnv,
    from: usize,
    to: usize,
    cond: Option<&CellPredicate>,
) -> CoreResult<bool> {
    if cond.is_none() {
        return Ok(true);
    }
    for r in from..to {
        if !row_satisfies(syntax, env, r, cond)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn cells_satisfy(
    syntax: &SyntaxCore,
    env: &EvalEnv,
    cells: &[(usize, usize)],
    from: usize,
    to: usize,
    cond: Option<&CellPredicate>,
) -> CoreResult<bool> {
    let Some(cond) = cond else { return Ok(true) };
    for &(r, c) in &cells[from..to] {
        if !cond.test(syntax.cell(r, c), (r, c), env)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn resolve_idd(
    spec: &ContentSpec,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    row: usize,
    col: usize,
) -> CoreResult<Idd> {
    match spec {
        ContentSpec::Atomic(a) => Ok(a.idd),
        ContentSpec::Delimited(d) => Ok(d.atom.idd),
        ContentSpec::Compound(_) => Ok(Idd::Val),
        ContentSpec::Conditional(c) => {
            let branch = if c.condition.test(syntax.cell(row, col), (row, col), env)? {
                &c.positive
            } else {
                &c.negative
            };
            resolve_idd(branch, syntax, env, row, col)
        }
    }
}

// ---------------------------------------------------------------- greedy fast path

/// Only a first-path match without continuation failures may be accepted.
/// Any such failure delegates to the complete hierarchical search instead.
enum FastMatch {
    Complete(Option<SyntaxMatch>),
    Backtrack,
}

enum FastOutcome {
    Position(usize),
    Backtrack,
}

type FastResult = CoreResult<Option<FastOutcome>>;

fn fast_match_patterns<P>(
    patterns: &[P],
    element_index: usize,
    state: &mut MatchState,
    quantifier_of: &dyn Fn(&P) -> Quantifier,
    dispatch: &mut dyn FnMut(&P, usize, &mut MatchState) -> FastResult,
) -> FastResult {
    let mut i = element_index;
    for j in 0..patterns.len() {
        let pattern = &patterns[j];
        let q = quantifier_of(pattern);
        let mut min = q.min();
        let max = q.max();
        let mut count = 0;
        while count < max {
            let saved = state.snapshot();
            match dispatch(pattern, i, state)? {
                Some(FastOutcome::Position(next)) => {
                    count += 1;
                    if next == i {
                        min = 0;
                        break;
                    }
                    i = next;
                }
                Some(FastOutcome::Backtrack) => return Ok(Some(FastOutcome::Backtrack)),
                None => {
                    state.restore(saved);
                    break;
                }
            }
        }
        if count < min {
            return Ok(Some(FastOutcome::Backtrack));
        }
        if j < patterns.len() - 1 && count > 0 {
            match fast_match_patterns(&patterns[j + 1..], i, state, quantifier_of, dispatch)? {
                Some(FastOutcome::Position(next)) => return Ok(Some(FastOutcome::Position(next))),
                Some(FastOutcome::Backtrack) => return Ok(Some(FastOutcome::Backtrack)),
                None => return Ok(Some(FastOutcome::Backtrack)),
            }
        }
        if j == patterns.len() - 1 {
            return Ok(Some(FastOutcome::Position(i)));
        }
    }
    Ok(Some(FastOutcome::Position(i)))
}

fn fast_dispatch_cell(
    pattern: &Arc<CellPattern>,
    cells: &[(usize, usize)],
    cell_index: usize,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    state: &mut MatchState,
) -> FastResult {
    if cell_index >= cells.len() {
        return Ok(None);
    }
    let (r, c) = cells[cell_index];
    if let Some(cond) = &pattern.condition {
        if !cond.test(syntax.cell(r, c), (r, c), env)? {
            return Ok(None);
        }
    }
    if let Some(cs) = &pattern.content_spec {
        if resolve_idd(cs, syntax, env, r, c)? != Idd::Skip {
            state.pairs.push((pattern.clone(), (r, c)));
        }
    }
    Ok(Some(FastOutcome::Position(cell_index + 1)))
}

fn fast_dispatch_subrow(
    pattern: &SubrowPattern,
    cells: &[(usize, usize)],
    cell_index: usize,
    row_index: usize,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    state: &mut MatchState,
) -> FastResult {
    let saved = state.snapshot();
    let inner = fast_match_patterns(
        &pattern.cell_patterns,
        cell_index,
        state,
        &|p: &Arc<CellPattern>| p.quantifier,
        &mut |p, i, st| fast_dispatch_cell(p, cells, i, syntax, env, st),
    )?;
    let Some(FastOutcome::Position(next)) = inner else {
        if matches!(inner, Some(FastOutcome::Backtrack)) {
            return Ok(Some(FastOutcome::Backtrack));
        }
        state.restore(saved);
        return Ok(None);
    };
    if !cells_satisfy(syntax, env, cells, cell_index, next, pattern.condition.as_ref())? {
        state.restore(saved);
        return Ok(None);
    }
    if next > cell_index {
        state.subrows.push((
            row_index,
            cells[cell_index].1,
            cells[next - 1].1,
        ));
    }
    Ok(Some(FastOutcome::Position(next)))
}

fn fast_dispatch_row(
    pattern: &RowPattern,
    row_index: usize,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    state: &mut MatchState,
) -> FastResult {
    if row_index >= syntax.num_rows {
        return Ok(None);
    }
    if !row_satisfies(syntax, env, row_index, pattern.condition.as_ref())? {
        return Ok(None);
    }
    let mut cells = std::mem::take(&mut state.cells);
    syntax.cells_of_row_into(row_index, &mut cells);
    let saved = state.snapshot();
    let inner = fast_match_patterns(
        &pattern.subrow_patterns,
        0,
        state,
        &|p: &Arc<SubrowPattern>| p.quantifier,
        &mut |p, i, st| fast_dispatch_subrow(p, &cells, i, row_index, syntax, env, st),
    )?;
    state.cells = cells;
    match inner {
        Some(FastOutcome::Position(next)) if next == state.cells.len() => {
            Ok(Some(FastOutcome::Position(row_index + 1)))
        }
        Some(FastOutcome::Backtrack) => Ok(Some(FastOutcome::Backtrack)),
        _ => {
            state.restore(saved);
            Ok(None)
        }
    }
}

fn fast_dispatch_subtable(
    pattern: &SubtablePattern,
    row_index: usize,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    state: &mut MatchState,
) -> FastResult {
    let saved = state.snapshot();
    let inner = fast_match_patterns(
        &pattern.row_patterns,
        row_index,
        state,
        &|p: &Arc<RowPattern>| p.quantifier,
        &mut |p, i, st| fast_dispatch_row(p, i, syntax, env, st),
    )?;
    let Some(FastOutcome::Position(next)) = inner else {
        if matches!(inner, Some(FastOutcome::Backtrack)) {
            return Ok(Some(FastOutcome::Backtrack));
        }
        state.restore(saved);
        return Ok(None);
    };
    if !rows_satisfy(syntax, env, row_index, next, pattern.condition.as_ref())? {
        state.restore(saved);
        return Ok(None);
    }
    if next > row_index {
        state.subtables.push((row_index, next - 1));
    }
    Ok(Some(FastOutcome::Position(next)))
}

fn fast_syntax_match(
    atp: &TablePattern,
    syntax: &SyntaxCore,
    env: &EvalEnv,
) -> CoreResult<FastMatch> {
    if !rows_satisfy(syntax, env, 0, syntax.num_rows, atp.condition.as_ref())? {
        return Ok(FastMatch::Complete(None));
    }
    let mut state = MatchState::default();
    let outcome = fast_match_patterns(
        &atp.subtable_patterns,
        0,
        &mut state,
        &|p: &Arc<SubtablePattern>| p.quantifier,
        &mut |p, i, st| fast_dispatch_subtable(p, i, syntax, env, st),
    )?;
    match outcome {
        Some(FastOutcome::Position(next)) if next == syntax.num_rows => {
            Ok(FastMatch::Complete(Some(state.into_syntax_match())))
        }
        Some(FastOutcome::Backtrack) => Ok(FastMatch::Backtrack),
        _ => Ok(FastMatch::Backtrack),
    }
}

// ---------------------------------------------------------------- dispatchers

fn dispatch_cell<'a>(
    pattern: &'a Arc<CellPattern>,
    cells: &[(usize, usize)],
    cell_index: usize,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    state: SharedState<'a>,
) -> SearchIter<'a> {
    let outcome = (|| {
        if cell_index >= cells.len() {
            return Ok(None);
        }
        let (r, c) = cells[cell_index];
        if let Some(cond) = &pattern.condition {
            if !cond.test(syntax.cell(r, c), (r, c), env)? {
                return Ok(None);
            }
        }
        if let Some(cs) = &pattern.content_spec {
            if resolve_idd(cs, syntax, env, r, c)? != Idd::Skip {
                state.borrow_mut().pairs.push((pattern.clone(), (r, c)));
            }
        }
        Ok(Some(cell_index + 1))
    })();
    let outcome = match outcome {
        Ok(Some(outcome)) => Some(Ok(outcome)),
        Ok(None) => None,
        Err(e) => Some(Err(e)),
    };
    SearchIter::Once(outcome)
}

fn dispatch_subrow<'a>(
    pattern: &'a Arc<SubrowPattern>,
    cells: Arc<[(usize, usize)]>,
    cell_index: usize,
    row_index: usize,
    syntax: &'a SyntaxCore,
    env: &'a EvalEnv<'a>,
    state: SharedState<'a>,
) -> SearchIter<'a> {
    let inner_cells = cells.clone();
    let inner = match_patterns(
        &pattern.cell_patterns,
        cell_index,
        state,
        |p: &Arc<CellPattern>| p.quantifier,
        move |p: &'a Arc<CellPattern>, i, state| {
            dispatch_cell(p, &inner_cells, i, syntax, env, state)
        },
    );
    SearchIter::boxed(inner.filter_map(move |outcome| {
        let next = match outcome {
            Ok(outcome) => outcome,
            Err(e) => return Some(Err(e)),
        };
        match cells_satisfy(
            syntax,
            env,
            &cells,
            cell_index,
            next,
            pattern.condition.as_ref(),
        ) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => return Some(Err(e)),
        }
        // Empty substructures match but are not materialized in the syntax layer.
        if next > cell_index {
            state.borrow_mut().subrows.push((
                row_index,
                cells[cell_index].1,
                cells[next - 1].1,
            ));
        }
        Some(Ok(next))
    }))
}

fn dispatch_row<'a>(
    pattern: &'a Arc<RowPattern>,
    row_index: usize,
    syntax: &'a SyntaxCore,
    env: &'a EvalEnv<'a>,
    state: SharedState<'a>,
) -> SearchIter<'a> {
    if row_index >= syntax.num_rows {
        return SearchIter::empty();
    }
    match row_satisfies(syntax, env, row_index, pattern.condition.as_ref()) {
        Ok(true) => {}
        Ok(false) => return SearchIter::empty(),
        Err(e) => return SearchIter::once(Err(e)),
    }
    let cells: Arc<[(usize, usize)]> = syntax.cells_of_row(row_index).into();
    let inner_cells = cells.clone();
    let inner = match_patterns(
        &pattern.subrow_patterns,
        0,
        state,
        |p: &Arc<SubrowPattern>| p.quantifier,
        move |p: &'a Arc<SubrowPattern>, i, state| {
            dispatch_subrow(p, inner_cells.clone(), i, row_index, syntax, env, state)
        },
    );
    SearchIter::boxed(inner.filter_map(move |outcome| match outcome {
        Ok(next) if next == cells.len() => Some(Ok(row_index + 1)),
        Ok(_) => None,
        Err(e) => Some(Err(e)),
    }))
}

fn dispatch_subtable<'a>(
    pattern: &'a Arc<SubtablePattern>,
    row_index: usize,
    syntax: &'a SyntaxCore,
    env: &'a EvalEnv<'a>,
    state: SharedState<'a>,
) -> SearchIter<'a> {
    let inner = match_patterns(
        &pattern.row_patterns,
        row_index,
        state,
        |p: &Arc<RowPattern>| p.quantifier,
        move |p: &'a Arc<RowPattern>, i, state| dispatch_row(p, i, syntax, env, state),
    );
    SearchIter::boxed(inner.filter_map(move |outcome| {
        let next = match outcome {
            Ok(outcome) => outcome,
            Err(e) => return Some(Err(e)),
        };
        match rows_satisfy(syntax, env, row_index, next, pattern.condition.as_ref()) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => return Some(Err(e)),
        }
        if next > row_index {
            state.borrow_mut().subtables.push((row_index, next - 1));
        }
        Some(Ok(next))
    }))
}

// ---------------------------------------------------------------- SyntaxMatcher

pub struct SyntaxMatch {
    pub pairs: Vec<(Arc<CellPattern>, (usize, usize))>,
    pub subtables: Vec<(usize, usize)>,
    pub subrows: Vec<(usize, usize, usize)>,
}

pub(crate) fn for_each_syntax_match(
    atp: &TablePattern,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    visitor: &mut dyn FnMut(SyntaxMatch) -> CoreResult<bool>,
) -> CoreResult<bool> {
    if !rows_satisfy(syntax, env, 0, syntax.num_rows, atp.condition.as_ref())? {
        return Ok(false);
    }
    let state = RefCell::new(MatchState::default());
    let matches = match_patterns(
        &atp.subtable_patterns,
        0,
        &state,
        |p: &Arc<SubtablePattern>| p.quantifier,
        |p, i, state| dispatch_subtable(p, i, syntax, env, state),
    );
    for outcome in matches {
        let next = outcome?;
        if next == syntax.num_rows && visitor(state.borrow().to_syntax_match())? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn syntax_match(
    atp: &TablePattern,
    syntax: &SyntaxCore,
    env: &EvalEnv,
) -> CoreResult<Option<SyntaxMatch>> {
    if let FastMatch::Complete(result) = fast_syntax_match(atp, syntax, env)? {
        return Ok(result);
    }
    let mut result = None;
    for_each_syntax_match(atp, syntax, env, &mut |candidate| {
        result = Some(candidate);
        Ok(true)
    })?;
    Ok(result)
}

// ---------------------------------------------------------------- SemanticConstructor

/// A soft failure of semantic construction (Java `MatchException`):
/// `AtpMatcher.match` rejects the current candidate and resumes the search.
pub enum SemErr {
    Match(#[allow(dead_code)] String),
    Other(CoreErr),
}

impl From<CoreErr> for SemErr {
    fn from(e: CoreErr) -> Self {
        SemErr::Other(e)
    }
}

/// The source text of an atomic item: the whole cell text (shared with the
/// cell when no extractor rewrites it) or a segment of it.
#[derive(Clone, Copy)]
enum Source<'a> {
    Whole(&'a Text),
    Segment(&'a str),
}

impl<'a> Source<'a> {
    fn as_str(&self) -> &'a str {
        match self {
            Source::Whole(t) => t,
            Source::Segment(s) => s,
        }
    }
}

fn process_atomic(
    atomic: &AtomicSpec,
    row: usize,
    col: usize,
    source: Source<'_>,
    item_index: usize,
    span: (usize, usize),
    sem: &mut SemanticsCore,
) -> Result<(), SemErr> {
    if atomic.idd == Idd::Skip {
        return Ok(());
    }
    let s: Text = match (&atomic.extractor, source) {
        (Some(x), _) => Text::from(x.apply(source.as_str()).map_err(SemErr::Other)?),
        (None, Source::Whole(t)) => t.clone(),
        (None, Source::Segment(seg)) => Text::from(seg),
    };
    let ty = atomic.idd.to_item_type().map_err(SemErr::Other)?;
    let item_id = sem.cell_items.len();
    sem.cell_items.push(CellItem {
        s,
        tags: atomic.tags.clone(),
        index: item_index as u32,
        row,
        col,
        ty,
        span: (span.0 as u32, span.1 as u32),
    });
    for action_spec in &atomic.actions {
        let action = instantiate_action(ItemId::Cell(item_id), action_spec, sem)?;
        sem.actions.push(action);
    }
    Ok(())
}

/// Parts of a literal split, verbatim, as (part position, part text, byte span
/// in the original cell text); `base` is the offset of `text` within that cell
/// text. Per `def:delimited-content-spec` parts are passed on untrimmed and empty
/// parts are kept, so `n` parts always yield indices `0..n-1`; whitespace removal
/// is opt-in via the atom's extractor (`=TRIM` / `=NORM`).
fn split_with_spans(delim: &str, text: &str, base: usize) -> Vec<(usize, String, (usize, usize))> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, part) in split_literal(delim, text).into_iter().enumerate() {
        let from = base + start;
        let to = from + part.len();
        start += part.len() + delim.len();
        out.push((i, part, (from, to)));
    }
    out
}

fn process_delimited(
    d: &DelimitedSpec,
    row: usize,
    col: usize,
    text: &str,
    sem: &mut SemanticsCore,
) -> Result<(), SemErr> {
    for (i, part, span) in split_with_spans(&d.delimiter, text, 0) {
        process_atomic(&d.atom, row, col, Source::Segment(&part), i, span, sem)?;
    }
    Ok(())
}

fn process_compound(
    comp: &CompoundSpec,
    row: usize,
    col: usize,
    text: &str,
    sem: &mut SemanticsCore,
) -> Result<(), SemErr> {
    let mut pos: usize = 0; // byte offset
    let mut item_index: usize = 0;
    let segments = &comp.segments;

    for i in 0..segments.len() {
        let seg = &segments[i];
        if !seg.leading_delimiter.is_empty() {
            match text[pos..].find(&seg.leading_delimiter) {
                Some(rel) => pos = pos + rel + seg.leading_delimiter.len(),
                None => {
                    return Err(SemErr::Match(format!(
                        "Expected delimiter '{}' not found in cell text at pos {}: '{}'",
                        seg.leading_delimiter, pos, text
                    )))
                }
            }
        }

        let next_delim: &str = if i < segments.len() - 1 {
            &segments[i + 1].leading_delimiter
        } else {
            &comp.trailing_delimiter
        };

        let end_pos = if !next_delim.is_empty() {
            match text[pos..].find(next_delim) {
                Some(rel) => pos + rel,
                None => text.len(),
            }
        } else {
            text.len()
        };

        let substring = &text[pos..end_pos];
        match &seg.spec {
            ContentSpec::Atomic(a) => {
                process_atomic(a, row, col, Source::Segment(substring), item_index, (pos, end_pos), sem)?;
                item_index += 1;
            }
            ContentSpec::Delimited(d) => {
                for (_, part, span) in split_with_spans(&d.delimiter, substring, pos) {
                    process_atomic(&d.atom, row, col, Source::Segment(&part), item_index, span, sem)?;
                    item_index += 1;
                }
            }
            _ => unreachable!("compound segment restricted to atomic/delimited"),
        }
        if !next_delim.is_empty() {
            pos = end_pos;
        }
    }
    Ok(())
}

fn process_content_spec(
    cs: &ContentSpec,
    row: usize,
    col: usize,
    syntax: &SyntaxCore,
    env: &EvalEnv,
    sem: &mut SemanticsCore,
) -> Result<(), SemErr> {
    match cs {
        ContentSpec::Atomic(a) => {
            let text = syntax.cell(row, col).text.clone();
            let span = (0, text.len());
            process_atomic(a, row, col, Source::Whole(&text), 0, span, sem)
        }
        ContentSpec::Delimited(d) => {
            let text = syntax.cell(row, col).text.clone();
            process_delimited(d, row, col, &text, sem)
        }
        ContentSpec::Compound(c) => {
            let text = syntax.cell(row, col).text.clone();
            process_compound(c, row, col, &text, sem)
        }
        ContentSpec::Conditional(c) => {
            let take_pos = c
                .condition
                .test(syntax.cell(row, col), (row, col), env)
                .map_err(SemErr::Other)?;
            let branch = if take_pos { &c.positive } else { &c.negative };
            process_content_spec(branch, row, col, syntax, env, sem)
        }
    }
}

fn get_or_create_context_item(sem: &mut SemanticsCore, lit: &CtxLiteral) -> usize {
    for (i, item) in sem.ctx_items.iter().enumerate() {
        if *item.s == *lit.text && item.ty == lit.ty {
            return i;
        }
    }
    sem.ctx_items.push(CtxItem {
        s: Text::from(lit.text.as_str()),
        ty: lit.ty,
        const_value: None,
    });
    sem.ctx_items.len() - 1
}

fn to_provider_inst(
    spec: &ProviderSpec,
    sem: &mut SemanticsCore,
    lenient: bool,
) -> Result<ProviderInst, SemErr> {
    if let Some(lit) = &spec.context_literal {
        if lit.const_value.is_some() {
            // Fresh (identity-distinct) context item per provider, like Java.
            sem.ctx_items.push(CtxItem {
                s: Text::from(lit.text.as_str()),
                ty: ItemType::Attribute,
                const_value: lit.const_value.as_deref().map(Text::from),
            });
            return Ok(ProviderInst::Ctx {
                items: vec![sem.ctx_items.len() - 1],
                kind: CtxKind::Unrestricted,
            });
        }
        let idx = get_or_create_context_item(sem, lit);
        return Ok(ProviderInst::Ctx {
            items: vec![idx],
            kind: lit.kind(),
        });
    }
    let cond = spec
        .filter_condition
        .clone()
        .ok_or_else(|| SemErr::Other("filterCondition".into()))?;
    let scope = CandidateScope::of_cond(&cond);
    Ok(ProviderInst::Cell {
        cond,
        order: spec.traversal_order,
        cardinality: spec.cardinality,
        kind: spec.target_item_kind.unwrap_or(CellKind::Unrestricted),
        exclude_anchor: true,
        lenient,
        scope,
    })
}

/// Instantiates an action for an anchor. The anchor-independent part is
/// shared by all anchors of the same spec, except when a provider carries a
/// context literal with a constant value: that provider creates a fresh
/// (identity-distinct) context item per instance, like Java, so such specs
/// are instantiated per anchor.
fn instantiate_action(
    anchor: ItemId,
    action_spec: &ActionSpec,
    sem: &mut SemanticsCore,
) -> Result<ActionInst, SemErr> {
    let key = action_spec as *const ActionSpec as usize;
    if let Some(template) = sem.action_templates.get(&key) {
        return Ok(ActionInst::new(anchor, template.clone()));
    }
    let template = std::sync::Arc::new(instantiate_template(action_spec, sem)?);
    let per_instance = action_spec
        .providers
        .iter()
        .any(|p| p.context_literal.as_ref().is_some_and(|l| l.const_value.is_some()));
    if !per_instance {
        sem.action_templates.insert(key, template.clone());
    }
    Ok(ActionInst::new(anchor, template))
}

fn instantiate_template(
    action_spec: &ActionSpec,
    sem: &mut SemanticsCore,
) -> Result<ActionTemplate, SemErr> {
    let delim = action_spec.delimiter.clone().unwrap_or_default();
    let op = match action_spec.operation_type {
        OperationType::Fill => OpInst::Fill(delim),
        OperationType::Prefix => OpInst::Prefix(delim),
        OperationType::Suffix => OpInst::Suffix(delim),
        OperationType::Avp => OpInst::Avp,
        OperationType::Rec => OpInst::Rec,
        OperationType::Concat => OpInst::Concat(action_spec.key.clone()),
        OperationType::Join => OpInst::Join(action_spec.key.clone()),
    };
    let mut providers = Vec::with_capacity(action_spec.providers.len());
    for ps in &action_spec.providers {
        providers.push(to_provider_inst(ps, sem, action_spec.inherited)?);
    }
    Ok(ActionTemplate { providers, op, inherited: action_spec.inherited })
}

pub fn construct_semantics(
    pairs: &[(Arc<CellPattern>, (usize, usize))],
    context_items: Vec<CtxItem>,
    syntax: &SyntaxCore,
    env: &EvalEnv,
) -> Result<SemanticsCore, SemErr> {
    let mut sem = SemanticsCore {
        cell_items: Vec::new(),
        ctx_items: context_items,
        actions: Vec::new(),
        action_templates: HashMap::new(),
    };
    for (pattern, (r, c)) in pairs {
        let Some(cs) = &pattern.content_spec else { continue };
        process_content_spec(cs, *r, *c, syntax, env, &mut sem)?;
    }
    // The template cache is keyed by spec addresses of this pattern only.
    sem.action_templates = HashMap::new();
    Ok(sem)
}

// ---------------------------------------------------------------- AtpMatcher

fn apply_subrow(syntax: &mut SyntaxCore, row: usize, col_start: usize, col_end: usize) -> CoreResult<()> {
    let current = &syntax.rows[row].subrows;
    let is_default = col_start == 0
        && col_end == syntax.num_cols - 1
        && current.len() == 1
        && current[0].col_start == 0
        && current[0].col_end == syntax.num_cols - 1;
    if !is_default {
        syntax.define_subrow(row, col_start, col_end)?;
    }
    Ok(())
}

/// `AtpMatcher.applyMatchedStructure`.
pub fn apply_structure(syntax: &mut SyntaxCore, result: &SyntaxMatch) -> CoreResult<()> {
    let mut starts: Vec<usize> = result.subtables.iter().map(|&(s, _)| s).collect();
    starts.sort_unstable();
    starts.dedup();
    let has_default_subtable = starts.len() == 1
        && starts[0] == 0
        && syntax.subtables.len() == 1
        && syntax.subtables[0].row_start == 0
        && syntax.subtables[0].row_end == syntax.num_rows - 1;
    if !starts.is_empty() && !has_default_subtable {
        syntax.define_subtables(&starts)?;
    }
    if result.subrows.is_sorted_by(|a, b| (a.0, a.1) <= (b.0, b.1)) {
        for &(row, col_start, col_end) in &result.subrows {
            apply_subrow(syntax, row, col_start, col_end)?;
        }
    } else {
        let mut subrows = result.subrows.clone();
        subrows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        for (row, col_start, col_end) in subrows {
            apply_subrow(syntax, row, col_start, col_end)?;
        }
    }
    Ok(())
}

/// Constructs each complete candidate in greedy order. The visitor may reject
/// a semantically valid candidate (for example, after interpretation failure).
/// It receives the unmodified input and the candidate structure, which can be
/// applied to a clone for interpretation. The input changes only after acceptance.
pub(crate) fn match_atp_with<T>(
    atp: &TablePattern,
    syntax: &mut SyntaxCore,
    context_items: Vec<CtxItem>,
    py_table: Option<&PyTableHandle>,
    mut accept: impl FnMut(SemanticsCore, &SyntaxCore, &SyntaxMatch) -> CoreResult<Option<T>>,
) -> CoreResult<Option<T>> {
    let mut skip_first = false;
    let fast_selected = {
        let env = EvalEnv { syntax, py_table };
        match fast_syntax_match(atp, syntax, &env)? {
            FastMatch::Complete(Some(candidate)) => {
                match construct_semantics(&candidate.pairs, context_items.clone(), syntax, &env) {
                    Ok(sem) => {
                        let accepted = accept(sem, syntax, &candidate)?;
                        skip_first = accepted.is_none();
                        accepted.map(|value| (value, candidate))
                    }
                    Err(SemErr::Match(_)) => {
                        skip_first = true;
                        None
                    }
                    Err(SemErr::Other(e)) => return Err(e),
                }
            }
            FastMatch::Complete(None) => return Ok(None),
            FastMatch::Backtrack => None,
        }
    };
    if let Some((value, mut candidate)) = fast_selected {
        candidate.pairs = Vec::new();
        apply_structure(syntax, &candidate)?;
        return Ok(Some(value));
    }

    let mut selected = None;
    {
        let env = EvalEnv { syntax, py_table };
        for_each_syntax_match(atp, syntax, &env, &mut |candidate| {
            if skip_first {
                skip_first = false;
                return Ok(false);
            }
            let sem =
                match construct_semantics(&candidate.pairs, context_items.clone(), syntax, &env) {
                    Ok(sem) => sem,
                    Err(SemErr::Match(_)) => return Ok(false),
                    Err(SemErr::Other(e)) => return Err(e),
                };
            match accept(sem, syntax, &candidate)? {
                Some(value) => {
                    selected = Some((value, candidate));
                    Ok(true)
                }
                None => Ok(false),
            }
        })?;
    }
    let Some((value, mut candidate)) = selected else {
        return Ok(None);
    };
    candidate.pairs = Vec::new();
    apply_structure(syntax, &candidate)?;
    Ok(Some(value))
}

pub(crate) fn match_atp_with_env(
    atp: &TablePattern,
    syntax: &mut SyntaxCore,
    context_items: Vec<CtxItem>,
    py_table: Option<&PyTableHandle>,
) -> CoreResult<Option<SemanticsCore>> {
    match_atp_with(atp, syntax, context_items, py_table, |sem, _, _| Ok(Some(sem)))
}

/// Matches and constructs semantics over an owned syntax.
#[allow(dead_code)]
pub fn match_atp(
    atp: &TablePattern,
    syntax: &mut SyntaxCore,
    context_items: Vec<CtxItem>,
) -> CoreResult<Option<SemanticsCore>> {
    match_atp_with_env(atp, syntax, context_items, None)
}

// ---------------------------------------------------------------- unit tests

/// `S_delim` (`def:delimited-content-spec`) decomposes the text into substrings
/// `s_k` in `Sigma*` and applies `S_atom` to each one verbatim: no trimming, no
/// dropping of empty parts. Whitespace removal is opt-in via the atom's string
/// extractor. Pinned normatively by `conformance/semantic/`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl::{compile, BindingsCore};

    // -------------------------------------------------------- split_with_spans

    /// One expected `split_with_spans` triple.
    fn part(index: usize, s: &str, from: usize, to: usize) -> (usize, String, (usize, usize)) {
        (index, s.to_string(), (from, to))
    }

    #[test]
    fn split_keeps_token_whitespace() {
        // "a, b" -> "a", " b": the leading space of the second token survives,
        // and its span covers the raw token, not a trimmed one.
        assert_eq!(
            split_with_spans(",", "a, b", 0),
            vec![part(0, "a", 0, 1), part(1, " b", 2, 4)]
        );
        // Trailing whitespace survives just the same.
        assert_eq!(
            split_with_spans(",", "c ,d", 0),
            vec![part(0, "c ", 0, 2), part(1, "d", 3, 4)]
        );
    }

    #[test]
    fn split_keeps_empty_tokens() {
        // "a,,b" -> three parts; the middle one is empty with a zero-width span.
        assert_eq!(
            split_with_spans(",", "a,,b", 0),
            vec![part(0, "a", 0, 1), part(1, "", 2, 2), part(2, "b", 3, 4)]
        );
    }

    #[test]
    fn split_keeps_edge_empty_tokens() {
        // A trailing delimiter yields a trailing empty part (Java `split(_, -1)`).
        assert_eq!(
            split_with_spans(",", "a,b,", 0),
            vec![part(0, "a", 0, 1), part(1, "b", 2, 3), part(2, "", 4, 4)]
        );
        // Symmetrically for a leading one.
        assert_eq!(
            split_with_spans(",", ",a", 0),
            vec![part(0, "", 0, 0), part(1, "a", 1, 2)]
        );
    }

    #[test]
    fn split_indices_are_contiguous() {
        // n parts always derive n items numbered 0..n-1, whatever they contain:
        // blank and empty parts no longer punch holes in the numbering.
        let parts = split_with_spans(",", " ,a,,  ,b, ", 0);
        assert_eq!(parts.len(), 6);
        assert_eq!(
            parts.iter().map(|(i, _, _)| *i).collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn split_spans_are_shifted_by_base() {
        // The compound path passes `base = pos`, so spans stay in whole-cell
        // coordinates. Here " b1, c1" sits at offset 3 of "a1, b1, c1".
        let cell = "a1, b1, c1";
        let parts = split_with_spans(",", &cell[3..], 3);
        assert_eq!(parts, vec![part(0, " b1", 3, 6), part(1, " c1", 7, 10)]);
        // Every span indexes back into the original cell text.
        for (_, s, (from, to)) in parts {
            assert_eq!(cell[from..to], s);
        }
    }

    #[test]
    fn split_spans_are_byte_exact_on_multibyte_text() {
        // "\u{43f}\u{440}, \u{431}" — two bytes per Cyrillic letter.
        let cell = "\u{43f}\u{440}, \u{431}";
        let parts = split_with_spans(",", cell, 0);
        assert_eq!(
            parts,
            vec![part(0, "\u{43f}\u{440}", 0, 4), part(1, " \u{431}", 5, 8)]
        );
        for (_, s, (from, to)) in parts {
            assert_eq!(cell[from..to], s);
        }
    }

    // ------------------------------------------------------- end to end (ATP)

    /// Items derived from the single cell of a 1x1 table, as (s, span, index).
    fn items_of(rtl: &str, text: &str) -> Vec<(String, (usize, usize), usize)> {
        let mut syntax = SyntaxCore::new(1, 1).unwrap();
        syntax.cell_mut(0, 0).set_text(text.to_string());
        let pattern = compile(rtl, &BindingsCore::default()).expect("compile");
        let sem = match_atp(&pattern, &mut syntax, Vec::new())
            .expect("match")
            .expect("pattern must match");
        sem.cell_items
            .iter()
            .map(|it| (it.s.to_string(), (it.span.0 as usize, it.span.1 as usize), it.index as usize))
            .collect()
    }

    /// One expected `items_of` triple.
    fn item(s: &str, from: usize, to: usize, index: usize) -> (String, (usize, usize), usize) {
        (s.to_string(), (from, to), index)
    }

    #[test]
    fn delimited_cell_derives_raw_items() {
        assert_eq!(
            items_of("[ [(VAL : CL*->REC){','}] ]", "a, b"),
            vec![item("a", 0, 1, 0), item(" b", 2, 4, 1)]
        );
    }

    #[test]
    fn delimited_cell_derives_an_item_per_empty_token() {
        assert_eq!(
            items_of("[ [(VAL : CL*->REC){','}] ]", "a,,b"),
            vec![item("a", 0, 1, 0), item("", 2, 2, 1), item("b", 3, 4, 2)]
        );
    }

    #[test]
    fn trim_extractor_opts_back_into_trimming() {
        // `=TRIM` applies to each substring separately, restoring the old values.
        // Spans stay raw: `CellItem.span` is deliberately pre-extractor.
        assert_eq!(
            items_of("[ [(VAL=TRIM : CL*->REC){','}] ]", "a, b"),
            vec![item("a", 0, 1, 0), item("b", 2, 4, 1)]
        );
        // …but it does not resurrect the dropping of empty tokens.
        assert_eq!(
            items_of("[ [(VAL=TRIM : CL*->REC){','}] ]", "a, ,b"),
            vec![item("a", 0, 1, 0), item("", 2, 3, 1), item("b", 4, 5, 2)]
        );
    }

    #[test]
    fn delimited_nested_in_compound_derives_raw_items() {
        // Segment 1 is atomic ("a1"), the remainder is a delimited segment. The
        // compound path numbers items with its own running counter, which stays
        // contiguous, and spans stay in whole-cell coordinates.
        let cell = "a1, b1, c1";
        let items = items_of("[ [VAL: CL*->REC ',' (VAL){','}] ]", cell);
        assert_eq!(
            items,
            vec![
                item("a1", 0, 2, 0),
                item(" b1", 3, 6, 1),
                item(" c1", 7, 10, 2),
            ]
        );
        for (s, (from, to), _) in items {
            assert_eq!(cell[from..to], s);
        }
    }
}

#[cfg(test)]
mod hierarchical_backtracking_tests {
    use super::*;
    use crate::interp::{interpret, InterpreterCfg};
    use crate::rtl::{compile, BindingsCore};

    fn table(rows: &[&[&str]]) -> SyntaxCore {
        SyntaxCore::from_rows(
            rows.iter()
                .map(|row| row.iter().map(|cell| cell.to_string()).collect())
                .collect(),
            None,
        )
        .unwrap()
    }

    fn find(rtl: &str, syntax: &SyntaxCore) -> Option<SyntaxMatch> {
        let pattern = compile(rtl, &BindingsCore::default()).expect("compile");
        let env = EvalEnv {
            syntax,
            py_table: None,
        };
        syntax_match(&pattern, syntax, &env).expect("match")
    }

    fn pair_positions(result: &SyntaxMatch) -> Vec<(usize, usize)> {
        result.pairs.iter().map(|&(_, position)| position).collect()
    }

    fn assert_default_structure(syntax: &SyntaxCore) {
        assert_eq!(syntax.subtables.len(), 1);
        assert_eq!(
            (syntax.subtables[0].row_start, syntax.subtables[0].row_end),
            (0, syntax.num_rows - 1)
        );
        for row in &syntax.rows {
            assert_eq!(row.subrows.len(), 1);
            assert_eq!(
                (row.subrows[0].col_start, row.subrows[0].col_end),
                (0, syntax.num_cols - 1)
            );
        }
    }

    #[test]
    fn nested_subtable_backtracks_into_row_repetition() {
        let syntax = table(&[&["A"], &["X"]]);
        let result = find("{ [ [VAL] ]+ } { [ ['X'? VAL] ] }", &syntax)
            .expect("A | X must be a complete match");
        assert_eq!(result.subtables, vec![(0, 0), (1, 1)]);
        assert_eq!(result.subrows, vec![(0, 0, 0), (1, 0, 0)]);
        assert_eq!(pair_positions(&result), vec![(0, 0), (1, 0)]);
    }

    #[test]
    fn fast_path_unmet_subtable_minimum_delegates_to_hierarchical_search() {
        let syntax = table(&[&["A"], &["B"]]);
        let rtl = "{ [ [VAL] ]+ }{2}";
        let result = find(rtl, &syntax).expect("A | B must satisfy two non-empty subtables");
        assert_eq!(result.subtables, vec![(0, 0), (1, 1)]);
        assert_eq!(result.subrows, vec![(0, 0, 0), (1, 0, 0)]);
        assert_eq!(pair_positions(&result), vec![(0, 0), (1, 0)]);

        let mut syntax = table(&[&["A"], &["B"]]);
        let pattern = compile(rtl, &BindingsCore::default()).unwrap();
        match_atp(&pattern, &mut syntax, Vec::new())
            .unwrap()
            .expect("the accepted structure must be applied");
        let boundaries: Vec<_> = syntax
            .subtables
            .iter()
            .map(|s| (s.row_start, s.row_end))
            .collect();
        assert_eq!(boundaries, vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn fast_path_unmet_subrow_minimum_delegates_to_hierarchical_search() {
        let syntax = table(&[&["A", "B"]]);
        let rtl = "[ { [VAL]+ }{2} ]";
        let result = find(rtl, &syntax).expect("A | B must satisfy two non-empty subrows");
        assert_eq!(result.subtables, vec![(0, 0)]);
        assert_eq!(result.subrows, vec![(0, 0, 0), (0, 1, 1)]);
        assert_eq!(pair_positions(&result), vec![(0, 0), (0, 1)]);

        let mut syntax = table(&[&["A", "B"]]);
        let pattern = compile(rtl, &BindingsCore::default()).unwrap();
        match_atp(&pattern, &mut syntax, Vec::new())
            .unwrap()
            .expect("the accepted structure must be applied");
        let boundaries: Vec<_> = syntax.rows[0]
            .subrows
            .iter()
            .map(|s| (s.col_start, s.col_end))
            .collect();
        assert_eq!(boundaries, vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn fast_path_unmet_minimum_still_enforces_the_lower_bound() {
        for (rtl, rows) in [
            ("{ [ [VAL] ]+ }{3}", table(&[&["A"], &["B"]])),
            ("[ { [VAL]+ }{3} ]", table(&[&["A", "B"]])),
        ] {
            let mut syntax = rows;
            let pattern = compile(rtl, &BindingsCore::default()).unwrap();
            assert!(match_atp(&pattern, &mut syntax, Vec::new())
                .unwrap()
                .is_none());
            assert_default_structure(&syntax);
        }
    }

    #[test]
    fn fast_path_fallback_preserves_the_first_greedy_match() {
        let syntax = table(&[&["X"], &["A"], &["X"]]);
        let result = find("{ [ [VAL] ]+ }* { [ ['X'? VAL] ] [ [VAL] ]* }", &syntax)
            .expect("the nested alternative must precede the old whole-occurrence fallback");
        assert_eq!(result.subtables, vec![(0, 1), (2, 2)]);
        assert_eq!(pair_positions(&result), vec![(0, 0), (1, 0), (2, 0)]);
    }

    #[test]
    fn nested_subrow_backtracks_into_cell_repetition() {
        let syntax = table(&[&["A", "B"]]);
        let result =
            find("[ { [VAL]+ } { ['B'? VAL] } ]", &syntax).expect("A | B must be a complete match");
        assert_eq!(result.subtables, vec![(0, 0)]);
        assert_eq!(result.subrows, vec![(0, 0, 0), (0, 1, 1)]);
        assert_eq!(pair_positions(&result), vec![(0, 0), (0, 1)]);
    }

    #[test]
    fn same_level_backtracking_still_works() {
        let syntax = table(&[&["A", "B"]]);
        let result = find("[ [VAL]+ ['B'? VAL] ]", &syntax).expect("same-level backtracking");
        assert_eq!(result.subrows, vec![(0, 0, 1)]);
        assert_eq!(pair_positions(&result), vec![(0, 0), (0, 1)]);
    }

    #[test]
    fn genuine_non_match_leaves_the_input_unchanged() {
        for (rtl, rows) in [
            (
                "{ [ [VAL] ]+ } { [ ['X'? VAL] ] }",
                table(&[&["A"], &["Y"]]),
            ),
            ("[ { [VAL]+ } { ['B'? VAL] } ]", table(&[&["A", "C"]])),
        ] {
            let mut syntax = rows;
            let pattern = compile(rtl, &BindingsCore::default()).unwrap();
            assert!(match_atp(&pattern, &mut syntax, Vec::new())
                .unwrap()
                .is_none());
            assert_default_structure(&syntax);
        }
    }

    #[test]
    fn complete_matches_follow_greedy_leftmost_order() {
        let syntax = table(&[&["A", "B"]]);
        let pattern = compile("[ { [VAL]+ } { [VAL]* } ]", &BindingsCore::default()).unwrap();
        let env = EvalEnv {
            syntax: &syntax,
            py_table: None,
        };
        let mut candidates = Vec::new();
        for_each_syntax_match(&pattern, &syntax, &env, &mut |candidate| {
            candidates.push(candidate);
            Ok(false)
        })
        .unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].subrows, vec![(0, 0, 1)]);
        assert_eq!(candidates[1].subrows, vec![(0, 0, 0), (0, 1, 1)]);
        for candidate in &candidates {
            assert_eq!(pair_positions(candidate), vec![(0, 0), (0, 1)]);
        }
        let first = syntax_match(&pattern, &syntax, &env).unwrap().unwrap();
        assert_eq!(first.subrows, candidates[0].subrows);
        assert_eq!(pair_positions(&first), pair_positions(&candidates[0]));
    }

    #[test]
    fn rejecting_a_candidate_resumes_the_next_uncontaminated_branch() {
        let syntax = table(&[&["A", "B"]]);
        let pattern = compile("[ { [VAL]+ } { [VAL]* } ]", &BindingsCore::default()).unwrap();
        let env = EvalEnv {
            syntax: &syntax,
            py_table: None,
        };
        let mut attempts = 0;
        let mut selected = None;
        assert!(
            for_each_syntax_match(&pattern, &syntax, &env, &mut |candidate| {
                attempts += 1;
                if attempts == 1 {
                    return Ok(false);
                }
                selected = Some(candidate);
                Ok(true)
            })
            .unwrap()
        );
        assert_eq!(attempts, 2);
        let selected = selected.unwrap();
        assert_eq!(selected.subrows, vec![(0, 0, 0), (0, 1, 1)]);
        assert_eq!(pair_positions(&selected), vec![(0, 0), (0, 1)]);
    }

    #[test]
    fn semantic_failure_retries_the_next_complete_match() {
        let mut syntax = table(&[&["left:value", "plain"]]);
        let pattern = compile(
            "[ { [VAL ':' VAL]+ } { [VAL]* } ]",
            &BindingsCore::default(),
        )
        .unwrap();
        let sem = match_atp(&pattern, &mut syntax, Vec::new())
            .unwrap()
            .expect("the second complete match is semantically valid");
        let items: Vec<_> = sem
            .cell_items
            .iter()
            .map(|item| item.s.to_string())
            .collect();
        assert_eq!(items, vec!["left", "value", "plain"]);
        assert_eq!(syntax.rows[0].subrows.len(), 2);
        assert_eq!(
            (
                syntax.rows[0].subrows[0].col_start,
                syntax.rows[0].subrows[0].col_end
            ),
            (0, 0)
        );
        assert_eq!(
            (
                syntax.rows[0].subrows[1].col_start,
                syntax.rows[0].subrows[1].col_end
            ),
            (1, 1)
        );
    }

    #[test]
    fn rejecting_every_semantic_candidate_leaves_no_partial_result() {
        let mut syntax = table(&[&["left:value", "plain"]]);
        let pattern = compile(
            "[ { [VAL ':' VAL]+ } { [VAL ':' VAL]* } ]",
            &BindingsCore::default(),
        )
        .unwrap();
        assert!(match_atp(&pattern, &mut syntax, Vec::new())
            .unwrap()
            .is_none());
        assert_default_structure(&syntax);
    }

    #[test]
    fn semantic_internal_errors_are_not_mismatches() {
        let mut syntax = table(&[&["left:value", "plain"]]);
        let pattern = compile(
            "[ { [VAL=REPL('(', '')]+ } { [VAL]* } ]",
            &BindingsCore::default(),
        )
        .unwrap();
        assert!(match_atp(&pattern, &mut syntax, Vec::new()).is_err());
        assert_default_structure(&syntax);
    }

    #[test]
    fn interpretation_failure_can_retry_through_the_candidate_visitor() {
        let mut syntax = table(&[&["x", "y"]]);
        let pattern = compile(
            "[ { [VAL : ST*->CONCAT]? } { [VAL : ()->REC]+ } ]",
            &BindingsCore::default(),
        )
        .unwrap();
        let cfg = InterpreterCfg {
            strict_preconditions: true,
            ..Default::default()
        };
        let mut attempts = 0;
        let result = match_atp_with(
            &pattern,
            &mut syntax,
            Vec::new(),
            None,
            |sem, syntax, candidate| {
                attempts += 1;
                let mut candidate_syntax = syntax.clone();
                apply_structure(&mut candidate_syntax, candidate)?;
                match interpret(&cfg, &candidate_syntax, &sem, None) {
                    Ok(out) => Ok(Some(out.recordset)),
                    Err(_) => Ok(None),
                }
            },
        )
        .unwrap();
        assert!(result.is_some());
        assert_eq!(attempts, 2);
        assert_eq!(syntax.rows[0].subrows.len(), 1);
        assert_eq!(
            (
                syntax.rows[0].subrows[0].col_start,
                syntax.rows[0].subrows[0].col_end
            ),
            (0, 1)
        );
    }

    #[test]
    fn resolve_idd_preserves_skip_and_compound_classification() {
        let syntax = table(&[&["x"]]);
        let env = EvalEnv {
            syntax: &syntax,
            py_table: None,
        };
        let atomic_skip = ContentSpec::Atomic(AtomicSpec {
            idd: Idd::Skip,
            extractor: None,
            tags: Vec::new(),
            actions: Vec::new(),
        });
        assert_eq!(
            resolve_idd(&atomic_skip, &syntax, &env, 0, 0).unwrap(),
            Idd::Skip
        );

        let plain_skip = compile("[ [SKIP] ]", &BindingsCore::default()).unwrap();
        let cell_pattern =
            &plain_skip.subtable_patterns[0].row_patterns[0].subrow_patterns[0].cell_patterns[0];
        assert!(cell_pattern.content_spec.is_none());
        assert!(syntax_match(&plain_skip, &syntax, &env)
            .unwrap()
            .unwrap()
            .pairs
            .is_empty());

        for (rtl, text, expected_idd, expected_pairs) in [
            ("[ [(SKIP){','}] ]", "x,y", Idd::Skip, 0),
            ("[ [BLANK? SKIP | VAL] ]", "", Idd::Skip, 0),
            ("[ [BLANK? SKIP | VAL] ]", "x", Idd::Val, 1),
            ("[ [SKIP '-' SKIP] ]", "-", Idd::Val, 1),
        ] {
            let syntax = table(&[&[text]]);
            let pattern = compile(rtl, &BindingsCore::default()).unwrap();
            let cell_pattern =
                &pattern.subtable_patterns[0].row_patterns[0].subrow_patterns[0].cell_patterns[0];
            let env = EvalEnv {
                syntax: &syntax,
                py_table: None,
            };
            let idd = resolve_idd(
                cell_pattern.content_spec.as_ref().unwrap(),
                &syntax,
                &env,
                0,
                0,
            )
            .unwrap();
            assert_eq!(idd, expected_idd, "{rtl}");
            let result = syntax_match(&pattern, &syntax, &env).unwrap().unwrap();
            assert_eq!(result.pairs.len(), expected_pairs, "{rtl}");
            if rtl == "[ [SKIP '-' SKIP] ]" {
                let mut syntax = syntax;
                let sem = match_atp(&pattern, &mut syntax, Vec::new())
                    .unwrap()
                    .unwrap();
                assert!(
                    sem.cell_items.is_empty(),
                    "all-skip compound derives no items"
                );
            }
        }
    }
}

#[cfg(test)]
mod structure_tests {
    use super::*;

    #[test]
    fn apply_structure_skips_only_an_existing_default_subrow() {
        let mut syntax = SyntaxCore::new(2, 3).unwrap();
        syntax.define_subtables(&[0, 1]).unwrap();
        syntax.define_subrow(0, 0, 1).unwrap();
        syntax.define_subrow(0, 2, 2).unwrap();
        let result = SyntaxMatch {
            pairs: Vec::new(),
            subtables: vec![(0, 1)],
            subrows: vec![(0, 0, 2), (1, 0, 2)],
        };
        apply_structure(&mut syntax, &result).unwrap();
        assert_eq!(syntax.subtables.len(), 1);
        assert_eq!((syntax.subtables[0].row_start, syntax.subtables[0].row_end), (0, 1));
        assert_eq!(syntax.rows[0].subrows.len(), 3);
        let last = syntax.rows[0].subrows.last().unwrap();
        assert_eq!((last.col_start, last.col_end), (0, 2));
        assert_eq!(syntax.rows[1].subrows.len(), 1);
        assert_eq!((syntax.rows[1].subrows[0].col_start, syntax.rows[1].subrows[0].col_end), (0, 2));
    }

    #[test]
    fn apply_structure_sorts_only_unordered_fallback() {
        let mut syntax = SyntaxCore::new(1, 2).unwrap();
        let result = SyntaxMatch {
            pairs: Vec::new(),
            subtables: vec![(0, 0)],
            subrows: vec![(0, 1, 1), (0, 0, 0)],
        };
        apply_structure(&mut syntax, &result).unwrap();
        let actual: Vec<_> = syntax.rows[0]
            .subrows
            .iter()
            .map(|subrow| (subrow.col_start, subrow.col_end))
            .collect();
        assert_eq!(actual, vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn cells_of_row_into_reuses_allocation() {
        let syntax = SyntaxCore::new(2, 2).unwrap();
        let mut cells = Vec::with_capacity(8);
        let pointer = cells.as_ptr();
        syntax.cells_of_row_into(0, &mut cells);
        assert_eq!(cells, vec![(0, 0), (0, 1)]);
        syntax.cells_of_row_into(1, &mut cells);
        assert_eq!(cells, vec![(1, 0), (1, 1)]);
        assert_eq!(cells.as_ptr(), pointer);
    }
}

/// Zero-width subrows and subtables (port of the `SyntaxMatcherTest` cases
/// added in jRegTab 0.7.1): a subrow whose cell patterns all matched zero
/// cells matches the empty sequence, is tried at the end of the row too, is
/// never repeated by `+`/`*`/`{n}` and does not appear in the syntax layer.
#[cfg(test)]
mod zero_width_tests {
    use super::*;
    use crate::rtl::{compile, BindingsCore};

    fn syntax() -> SyntaxCore {
        let mut s = SyntaxCore::new(3, 2).unwrap();
        for (r, c, t) in [(0, 0, "A"), (0, 1, "B"), (1, 0, "x"), (1, 1, "1"), (2, 0, "y"), (2, 1, "2")] {
            s.cell_mut(r, c).set_text(t.to_string());
        }
        s
    }

    fn matches(rtl: &str) -> (bool, SyntaxCore) {
        let mut s = syntax();
        let pattern = compile(rtl, &BindingsCore::default()).expect("compile");
        let sem = match_atp(&pattern, &mut s, Vec::new()).expect("match");
        (sem.is_some(), s)
    }

    #[test]
    fn empty_subrow_mid_row_and_tail() {
        for body in [
            "[VAL] { [BLANK]* } [VAL]",
            "[VAL] [VAL] { [BLANK]* }",
            "{ [BLANK]* } [VAL] [VAL]",
        ] {
            let (ok, s) = matches(&format!("[ [ATTR]+ ]\n[ {body} ]+"));
            assert!(ok, "{body}");
            // the empty subrow covers no cells: the non-empty subrows still
            // partition every row without gaps or overlaps
            for row in &s.rows {
                let mut next = 0;
                for sr in &row.subrows {
                    assert_eq!(sr.col_start, next, "{body}");
                    assert!(sr.col_end >= sr.col_start, "{body}");
                    next = sr.col_end + 1;
                }
                assert_eq!(next, s.num_cols, "{body}");
            }
        }
        // the explicit empty subrow splits the implicit cells into two subrows…
        let (_, s) = matches("[ [ATTR]+ ]\n[ [VAL] { [BLANK]* } [VAL] ]+");
        assert_eq!(s.rows[1].subrows.len(), 2);
        // …while a trailing one leaves the single implicit subrow alone
        let (_, s) = matches("[ [ATTR]+ ]\n[ [VAL] [VAL] { [BLANK]* } ]+");
        assert_eq!(s.rows[1].subrows.len(), 1);
    }

    #[test]
    fn empty_subrow_repeated_does_not_loop_and_satisfies_the_lower_bound() {
        for q in ["+", "*", "{1}", "{0}", "{3}"] {
            let (ok, _) = matches(&format!("[ [ATTR]+ ]\n[ [VAL] {{ [BLANK]* }}{q} [VAL] {{ [BLANK]* }}{q} ]+"));
            assert!(ok, "quantifier {q}");
        }
    }

    #[test]
    fn non_empty_subrows_still_partition_the_row() {
        let (ok, s) = matches("[ [ATTR]+ ]\n[ { [VAL] } { [VAL] } ]+");
        assert!(ok);
        assert_eq!(s.rows[1].subrows.len(), 2);
    }

    #[test]
    fn empty_subtable_all_rows_optional() {
        let (ok, s) = matches("{ [ [BLANK]+ ]* } [ [ATTR]+ ] [ [VAL] [VAL] ]+");
        assert!(ok);
        // the empty subtable adds no boundary: only the implicit subtable
        // holding the header and data row patterns remains
        assert_eq!(s.subtables.len(), 1);
        assert_eq!((s.subtables[0].row_start, s.subtables[0].row_end), (0, 2));
    }

    #[test]
    fn exactly_zero_consumes_nothing() {
        let (ok, _) = matches("[ [ATTR]+ ]\n[ [VAL]{0} [VAL] [VAL] ]+");
        assert!(ok);
        let (ok, _) = matches("[ [ATTR]+ ]\n[ [VAL]{1} [VAL]{1} ]+");
        assert!(ok);
        let (ok, _) = matches("[ [ATTR]+ ]\n[ [VAL]{0} ]+");
        assert!(!ok, "{{0}} matches nothing, so the row is not covered");
    }
}
