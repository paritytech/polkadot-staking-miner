//! The `max-flow-swap` election solver. It looks for the winner set with the highest
//! `minimal_stake`, the first field of the `ElectionScore` the chain compares.
//!
//! 1. Elect every candidate, then drop the one with the lowest backing until `desired` remain.
//! 2. Raise a target backing step by step. A max flow tells whether every winner can reach it. When
//!    some cannot, swap winners until they can.
//! 3. At the reached target, swap winners to raise `sum_stake`.
//! 4. Balance the stake. After the SDK pipeline, [`rounding`] fixes the `PerU16` rounding.
//!
//! The work is capped by a number of evaluations, not by time. Ties are broken by account hash.
//! The result depends only on the snapshot and the budget, not on the thread count or the
//! snapshot order. A [`Deadline`] can end the search earlier, then the result depends on time.

pub mod flow;
pub mod max_flow_swap;
pub mod rounding;

pub use max_flow_swap::{Params, solve};

use std::{
	cell::RefCell,
	collections::BTreeSet,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

/// What a search started on this thread gets besides the election input. The SDK's solver
/// interface has no place for it.
#[derive(Clone, Default)]
pub struct Context {
	/// Setting the flag stops the search at its next step.
	pub cancel: Option<Arc<AtomicBool>>,
	/// The winners to start from, see [`Params::start`].
	pub start: Option<Arc<Start>>,
	/// Ends the search early with the best set reached, see [`Deadline`].
	pub deadline: Option<Deadline>,
}

/// Ends a search early. Unlike the cancel flag, the search returns the best set it reached and
/// that result is used.
#[derive(Clone, Debug, Default)]
pub struct Deadline {
	/// Set by the caller when the search must end.
	pub reached: Arc<AtomicBool>,
	/// Set by the search when `reached` ended it before its budget or its last pass.
	pub cut: Arc<AtomicBool>,
}

impl Deadline {
	pub fn reached(&self) -> bool {
		self.reached.load(Ordering::Relaxed)
	}

	pub fn cut(&self) -> bool {
		self.cut.load(Ordering::Relaxed)
	}
}

/// Winners to start the search from, instead of the elimination. A start set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
	/// Encoded account IDs.
	pub winners: BTreeSet<Vec<u8>>,
	/// Winners whose voters have less stake than this in total are dropped. They cannot reach the
	/// score the set reached before, usually the claimed `minimal_stake` of its round.
	pub min_approval: u128,
}

std::thread_local! {
	static CONTEXT: RefCell<Context> = RefCell::new(Context::default());
}

/// Run `f` with `context` for any search started on this thread.
pub fn with_context<R>(context: Context, f: impl FnOnce() -> R) -> R {
	struct Reset(Context);
	impl Drop for Reset {
		fn drop(&mut self) {
			CONTEXT.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
		}
	}
	let _reset = Reset(CONTEXT.with(|c| c.replace(context)));
	f()
}

/// The context set by the enclosing [`with_context`] on this thread.
pub(crate) fn current_context() -> Context {
	CONTEXT.with(|c| c.borrow().clone())
}

/// Run `f` on every item, spread over `threads` threads. Results come back in item order.
///
/// Each thread makes its own working copy once with `init` and reuses it for its items.
pub(crate) fn par_map<T: Sync, S, R: Send>(
	items: &[T],
	threads: usize,
	init: impl Fn() -> S + Sync,
	f: impl Fn(&mut S, &T) -> R + Sync,
) -> Vec<R> {
	let chunk = items.len().div_ceil(threads.max(1)).max(1);
	if items.len() <= chunk {
		let mut copy = init();
		return items.iter().map(|it| f(&mut copy, it)).collect();
	}
	std::thread::scope(|s| {
		let handles: Vec<_> = items
			.chunks(chunk)
			.map(|ch| {
				let (init, f) = (&init, &f);
				s.spawn(move || {
					let mut copy = init();
					ch.iter().map(|it| f(&mut copy, it)).collect::<Vec<_>>()
				})
			})
			.collect();
		handles
			.into_iter()
			.flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
			.collect()
	})
}

/// Number of threads to use, `0` means all cores.
pub(crate) fn thread_count(threads: usize) -> usize {
	match threads {
		0 => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
		n => n,
	}
}

/// Work left for the search, in evaluations. Each evaluation scores one possible swap or step.
/// The search pays for a group of evaluations before handing it to the threads, so the work done
/// does not depend on the thread count.
///
/// The cancel flag and the deadline are read at the same points. A cancelled budget, or one whose
/// deadline is reached, is used up.
#[derive(Debug)]
pub(crate) struct Budget {
	left: u64,
	cancel: Option<Arc<AtomicBool>>,
	deadline: Option<Deadline>,
}

impl Budget {
	pub(crate) fn new(evaluations: u64, cancel: Option<Arc<AtomicBool>>) -> Self {
		Budget { left: evaluations, cancel, deadline: None }
	}

	pub(crate) fn with_deadline(self, deadline: Option<Deadline>) -> Self {
		Budget { deadline, ..self }
	}

	pub(crate) fn cancelled(&self) -> bool {
		self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed))
	}

	/// The deadline is reached. Records that it cut the search if work was left.
	fn past_deadline(&self) -> bool {
		let Some(deadline) = &self.deadline else { return false };
		let reached = deadline.reached();
		if reached && self.left > 0 {
			deadline.cut.store(true, Ordering::Relaxed);
		}
		reached
	}

	/// Pay for `n` evaluations. Returns false, and ends the budget, if fewer are left, it is
	/// cancelled or its deadline is reached. The evaluations left after a deadline stay counted,
	/// so the log tells how much the deadline cut.
	pub(crate) fn charge(&mut self, n: usize) -> bool {
		if self.cancelled() {
			self.left = 0;
			return false;
		}
		if self.past_deadline() {
			return false;
		}
		match self.left.checked_sub(n as u64) {
			Some(left) => {
				self.left = left;
				true
			},
			None => {
				self.left = 0;
				false
			},
		}
	}

	pub(crate) fn exhausted(&self) -> bool {
		self.left == 0 || self.cancelled() || self.past_deadline()
	}

	pub(crate) fn left(&self) -> u64 {
		self.left
	}

	/// Move up to `cap` evaluations into a separate budget. Return what is left with `give_back`.
	pub(crate) fn take(&mut self, cap: u64) -> Budget {
		let take = self.left.min(cap);
		self.left -= take;
		Budget::new(take, self.cancel.clone()).with_deadline(self.deadline.clone())
	}

	pub(crate) fn give_back(&mut self, part: Budget) {
		self.left += part.left;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn deadline_ends_the_budget_without_cancelling_it() {
		// GIVEN a budget whose deadline is reached
		let deadline = Deadline::default();
		deadline.reached.store(true, Ordering::Relaxed);
		let mut budget = Budget::new(100, None).with_deadline(Some(deadline.clone()));

		// WHEN the search pays for its next evaluations
		let paid = budget.charge(10);

		// THEN it gets none and records the cut, but the budget is not cancelled and keeps its
		// evaluations. A cancelled result is thrown away, a cut one is submitted, and the log
		// tells how much work the deadline cut
		assert!(!paid);
		assert!(budget.exhausted());
		assert!(!budget.cancelled());
		assert!(deadline.cut());
		assert_eq!(budget.left(), 100);
	}
}
