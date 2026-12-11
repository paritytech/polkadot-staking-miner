//! Election state, stake balancing, elimination and the search loop.

use super::{
	Budget,
	flow::{Flow, Graph, raise_target, sum_stake_swaps},
	thread_count,
};
use codec::Encode;
use polkadot_sdk::sp_npos_elections::{
	ElectionResult, Error, IdentifierT, PerThing128, StakedAssignment, VoteWeight,
	assignment_staked_to_ratio_normalized,
};
use std::{cmp::Reverse, collections::BTreeMap};

pub(crate) type Bal = u128;

/// Balancing iterations for a full balance.
const FULL_BALANCE_ITERS: usize = 300;
/// Balancing iterations after one elimination step or when scoring one swap.
const QUICK_BALANCE_ITERS: usize = 10;
/// Balancing stops when no edge moves by more than this (planck).
const TOLERANCE: Bal = 1000;

/// Work budget of a search without a start set. Slow, but enough to win from scratch.
pub const COLD_WORK_BUDGET: u64 = 50_000;

/// Solver parameters.
#[derive(Debug, Clone)]
pub struct Params {
	/// Most work from a start set, in evaluations. Each evaluation scores one possible swap or
	/// step. The search ends earlier once a pass improves nothing.
	pub work_budget: u64,
	/// Most work without a start set.
	pub cold_work_budget: u64,
	/// Threads, `0` = all cores. Changes the speed, not the result.
	pub threads: usize,
	/// Stops the search at its next step when set. The result is then incomplete and must be
	/// thrown away by whoever set it.
	pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
	/// Winners to start from, instead of the elimination. A start set.
	/// Those not in the snapshot or without voters are dropped. Missing seats go to the
	/// candidates with the most approval stake.
	pub start: Option<std::sync::Arc<super::Start>>,
	/// Ends the search early and keeps the best set reached. See [`super::Deadline`].
	pub deadline: Option<super::Deadline>,
}

/// Score of a balanced state, ordered like `ElectionScore`. Higher `min` is better, then higher
/// `sum`, then lower `sq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Score {
	pub min: Bal,
	pub sum: Bal,
	pub sq: Bal,
}

impl Ord for Score {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		(self.min, self.sum, Reverse(self.sq)).cmp(&(other.min, other.sum, Reverse(other.sq)))
	}
}

impl PartialOrd for Score {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

/// Election state by index. Targets and voters are sorted by account hash (see [`solve`]), so a
/// tie broken by index is broken by account hash.
#[derive(Clone)]
pub(crate) struct State {
	pub n: usize,
	pub stake: Vec<Bal>,
	/// Voter -> range in `tgt` and `w`.
	pub off: Vec<u32>,
	pub tgt: Vec<u32>,
	/// Stake of the voter on the edge.
	pub w: Vec<Bal>,
	/// Backing of each target.
	pub sup: Vec<Bal>,
	pub elected: Vec<bool>,
	/// Target -> voters.
	pub backers: Vec<Vec<u32>>,
}

impl State {
	pub fn new(n: usize, voters: &[(Bal, Vec<u32>)]) -> Self {
		let mut off = Vec::with_capacity(voters.len() + 1);
		let mut tgt = Vec::new();
		let mut backers = vec![Vec::new(); n];
		off.push(0u32);
		for (v, (_, ts)) in voters.iter().enumerate() {
			let mut ts = ts.clone();
			ts.sort_unstable();
			ts.dedup();
			for t in ts {
				tgt.push(t);
				backers[t as usize].push(v as u32);
			}
			off.push(tgt.len() as u32);
		}
		State {
			n,
			stake: voters.iter().map(|(s, _)| *s).collect(),
			off,
			w: vec![0; tgt.len()],
			tgt,
			sup: vec![0; n],
			elected: vec![false; n],
			backers,
		}
	}

	fn edges(&self, v: usize) -> std::ops::Range<usize> {
		self.off[v] as usize..self.off[v + 1] as usize
	}

	/// Spread the stake of `v` over its elected targets so their backings get as equal as
	/// possible. Returns the largest change on one edge.
	fn balance_voter(&mut self, v: usize, buf: &mut Vec<(Bal, usize)>) -> Bal {
		buf.clear();
		for e in self.edges(v) {
			let t = self.tgt[e] as usize;
			if self.elected[t] {
				buf.push((self.sup[t] - self.w[e], e));
			} else {
				self.w[e] = 0;
			}
		}
		let budget = self.stake[v];
		if buf.is_empty() {
			return 0;
		}
		buf.sort_unstable();
		// Fill the lowest `k` targets to the same backing.
		let mut k = 1;
		let mut cum = buf[0].0;
		while k < buf.len() && buf[k].0 * (k as Bal) - cum <= budget {
			cum += buf[k].0;
			k += 1;
		}
		let total = budget + cum;
		let (even, rem) = (total / k as Bal, (total % k as Bal) as usize);
		let mut max_change = 0;
		for (i, &(others, e)) in buf.iter().enumerate() {
			let nw = if i < k { even - others + Bal::from(i < rem) } else { 0 };
			max_change = max_change.max(nw.abs_diff(self.w[e]));
			self.w[e] = nw;
			self.sup[self.tgt[e] as usize] = others + nw;
		}
		max_change
	}

	/// Balance each voter's stake in turn until no edge moves by more than `tol`. Unelected targets
	/// must already have zero backing.
	pub fn balance(&mut self, iters: usize, tol: Bal) {
		let mut buf = Vec::with_capacity(32);
		for _ in 0..iters {
			let mut max_change = 0;
			for v in 0..self.stake.len() {
				max_change = max_change.max(self.balance_voter(v, &mut buf));
			}
			if max_change <= tol {
				return;
			}
		}
	}

	pub fn remove(&mut self, t: usize) {
		self.elected[t] = false;
		self.sup[t] = 0;
		let mut buf = Vec::with_capacity(32);
		for i in 0..self.backers[t].len() {
			let v = self.backers[t][i] as usize;
			for e in self.edges(v) {
				if self.tgt[e] as usize == t {
					self.w[e] = 0;
				}
			}
			self.balance_voter(v, &mut buf);
		}
	}

	pub fn score(&self) -> Score {
		(0..self.n).filter(|&t| self.elected[t]).fold(
			Score { min: Bal::MAX, sum: 0, sq: 0 },
			|s, t| {
				let x = self.sup[t];
				Score {
					min: s.min.min(x),
					sum: s.sum.saturating_add(x),
					sq: s.sq.saturating_add(x.saturating_mul(x)),
				}
			},
		)
	}

	/// The winner with the lowest backing.
	pub fn argmin(&self) -> Option<usize> {
		(0..self.n).filter(|&t| self.elected[t]).min_by_key(|&t| (self.sup[t], t))
	}

	/// Total stake of the voters of `t`.
	pub fn approval(&self, t: usize) -> Bal {
		self.backers[t].iter().map(|&v| self.stake[v as usize]).sum()
	}

	pub fn count(&self) -> usize {
		self.elected.iter().filter(|x| **x).count()
	}

	/// Stake of the voters of `c` that back no winner in `elected`.
	pub fn stake_gained(&self, elected: &[bool], c: usize) -> Bal {
		self.backers[c]
			.iter()
			.map(|&v| v as usize)
			.filter(|&v| !self.edges(v).any(|e| elected[self.tgt[e] as usize]))
			.map(|v| self.stake[v])
			.sum()
	}

	/// Stake of the voters whose only winner in `elected` is `t`.
	pub fn stake_lost(&self, elected: &[bool], t: usize) -> Bal {
		self.backers[t]
			.iter()
			.map(|&v| v as usize)
			.filter(|&v| self.edges(v).filter(|&e| elected[self.tgt[e] as usize]).count() == 1)
			.map(|v| self.stake[v])
			.sum()
	}
}

/// Elect every target with a voter, then drop the one with the lowest backing until `desired`
/// remain. Stops early, with too many winners, if `budget` is cancelled.
pub(crate) fn eliminate(st: &mut State, desired: usize, budget: &Budget) {
	for t in 0..st.n {
		st.elected[t] = !st.backers[t].is_empty();
	}
	st.balance(FULL_BALANCE_ITERS, TOLERANCE);
	while st.count() > desired && !budget.cancelled() {
		let Some(m) = st.argmin() else { break };
		st.remove(m);
		st.balance(QUICK_BALANCE_ITERS, TOLERANCE);
	}
	st.balance(FULL_BALANCE_ITERS, TOLERANCE);
}

/// Copy a flow into the state and spread the unused stake. Balancing a voter never lowers the
/// lowest backing, so every winner keeps at least the flow's target backing.
pub(crate) fn flow_to_state(fl: &Flow, st: &mut State) {
	st.elected.clone_from(&fl.in_set);
	st.w.clone_from(&fl.f);
	st.sup.iter_mut().for_each(|x| *x = 0);
	for e in 0..st.tgt.len() {
		st.sup[st.tgt[e] as usize] += st.w[e];
	}
	st.balance(FULL_BALANCE_ITERS, TOLERANCE);
}

/// Evaluations raising the target backing may use per pass, 2/5 of the budget. Near the top one
/// step can cost thousands of evaluations. The cap leaves the rest to the `sum_stake` swaps.
pub(crate) fn raise_target_cap(work_budget: u64) -> u64 {
	work_budget * 2 / 5
}

/// Start from the winners `start` instead of the elimination. Fills missing seats with the
/// candidates with the most approval stake, drops the lowest winners if there are too many.
pub(crate) fn start_from(st: &mut State, start: &[usize], desired: usize, budget: &Budget) {
	st.elected.iter_mut().for_each(|e| *e = false);
	for &t in start.iter().filter(|&&t| !st.backers[t].is_empty()) {
		st.elected[t] = true;
	}
	let mut fill: Vec<(Reverse<Bal>, usize)> = (0..st.n)
		.filter(|&t| !st.elected[t] && !st.backers[t].is_empty())
		.map(|t| (Reverse(st.approval(t)), t))
		.collect();
	fill.sort_unstable();
	let missing = desired.saturating_sub(st.count());
	for (_, t) in fill.into_iter().take(missing) {
		st.elected[t] = true;
	}
	st.balance(FULL_BALANCE_ITERS, TOLERANCE);
	while st.count() > desired && !budget.cancelled() {
		let Some(m) = st.argmin() else { break };
		st.remove(m);
		st.balance(QUICK_BALANCE_ITERS, TOLERANCE);
	}
	st.balance(FULL_BALANCE_ITERS, TOLERANCE);
}

/// From the balanced winner set in `st`, raise the target backing and run the `sum_stake` swaps,
/// pass after pass, until a pass does not improve the score, or neither raises the target nor
/// swaps, or the budget is used. Raising the
/// target may use at most `raise_target_cap` evaluations per pass, the `sum_stake` swaps 1/5 of
/// the budget. Returns the number of `sum_stake` swaps.
pub(crate) fn improve(
	st: &mut State,
	budget: &mut Budget,
	threads: usize,
	raise_target_cap: u64,
) -> usize {
	let mut sum_stake_swaps_total = 0;
	if st.count() == 0 {
		return sum_stake_swaps_total;
	}
	let sum_stake_swaps_cap = budget.left() / 5;
	let base = st.clone();
	let g = Graph::new(&base);
	while !budget.exhausted() {
		let before = st.score();
		let mut part = budget.take(raise_target_cap);
		let (mut fl, target_backing) =
			raise_target(&base, &g, &st.elected, before.min, &mut part, threads);
		budget.give_back(part);
		let mut part = budget.take(sum_stake_swaps_cap);
		let swaps = sum_stake_swaps(&mut fl, target_backing, &mut part, threads);
		budget.give_back(part);
		sum_stake_swaps_total += swaps;
		let mut next = st.clone();
		flow_to_state(&fl, &mut next);
		if next.score() > before {
			*st = next;
		}
		log::debug!(
			target: crate::prelude::LOG_TARGET,
			"max-flow-swap: target backing {target_backing}, {swaps} sum_stake swaps, score {:?}, {} evaluations left",
			st.score(),
			budget.left()
		);
		// A pass that neither raised the target nor swapped only balanced the same set again.
		// The passes after it would cost as much for a few planck.
		if st.score() <= before || (target_backing <= before.min && swaps == 0) {
			break;
		}
	}
	sum_stake_swaps_total
}

/// Sort key of an account: FNV-1a hash of the encoded account, then the account.
pub(crate) fn hash_key<A: Encode + Clone>(a: &A) -> (u64, A) {
	let h = a
		.encode()
		.iter()
		.fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3));
	(h, a.clone())
}

/// Run the solver.
///
/// Targets and voters are first sorted by account hash. All later ties are broken by that order,
/// so the result does not depend on the snapshot order.
pub fn solve<A: IdentifierT, P: PerThing128>(
	desired: usize,
	targets: Vec<A>,
	voters: Vec<(A, VoteWeight, impl IntoIterator<Item = A>)>,
	params: &Params,
) -> Result<ElectionResult<A, P>, Error> {
	let started = std::time::Instant::now();
	let threads = thread_count(params.threads);

	let mut targets = targets;
	targets.sort_by_cached_key(hash_key);
	targets.dedup();
	let index: BTreeMap<&A, u32> = targets.iter().enumerate().map(|(i, t)| (t, i as u32)).collect();

	let mut voters: Vec<(A, Bal, Vec<u32>)> = voters
		.into_iter()
		.map(|(who, stake, ts)| {
			let ts = ts.into_iter().filter_map(|t| index.get(&t).copied()).collect();
			(who, stake as Bal, ts)
		})
		.collect();
	voters.sort_by_cached_key(|v| hash_key(&v.0));

	let edges: Vec<(Bal, Vec<u32>)> = voters.iter().map(|(_, s, ts)| (*s, ts.clone())).collect();
	let mut st = State::new(targets.len(), &edges);

	let known: Vec<usize> = params
		.start
		.as_ref()
		.map(|start| {
			(0..targets.len())
				.filter(|&t| start.winners.contains(&targets[t].encode()))
				.collect()
		})
		.unwrap_or_default();
	let min_approval = params.start.as_ref().map_or(0, |start| start.min_approval);
	let start: Vec<usize> =
		known.iter().copied().filter(|&t| st.approval(t) >= min_approval).collect();
	let work_budget = if start.is_empty() { params.cold_work_budget } else { params.work_budget };
	let mut budget =
		Budget::new(work_budget, params.cancel.clone()).with_deadline(params.deadline.clone());
	if start.is_empty() {
		log::info!(
			target: crate::prelude::LOG_TARGET,
			"max-flow-swap: no usable start set, search from scratch with {work_budget} evaluations"
		);
		eliminate(&mut st, desired, &budget);
	} else {
		log::info!(
			target: crate::prelude::LOG_TARGET,
			"max-flow-swap: start set with {} of its {} winners in the snapshot, {} dropped with approval stake below {min_approval}, search with {work_budget} evaluations",
			known.len(),
			params.start.as_ref().map_or(0, |start| start.winners.len()),
			known.len() - start.len(),
		);
		start_from(&mut st, &start, desired, &budget);
	}
	let start = st.score();
	let swaps = improve(&mut st, &mut budget, threads, raise_target_cap(work_budget));

	log::info!(
		target: crate::prelude::LOG_TARGET,
		"max-flow-swap: minimal_stake {} at the start, {} after search, {} sum_stake swaps, {} of {} evaluations used{}, {} threads, {}ms",
		start.min,
		st.score().min,
		swaps,
		work_budget - budget.left(),
		work_budget,
		match (budget.cancelled(), params.deadline.as_ref().is_some_and(|d| d.cut()), budget.exhausted()) {
			(true, _, _) => ", cancelled",
			(false, true, _) => ", cut by the deadline",
			(false, false, true) => ", budget used up",
			(false, false, false) => "",
		},
		threads,
		started.elapsed().as_millis(),
	);

	let winners = (0..st.n)
		.filter(|&t| st.elected[t])
		.map(|t| (targets[t].clone(), st.sup[t]))
		.collect();
	let staked: Vec<StakedAssignment<A>> = voters
		.into_iter()
		.enumerate()
		.filter_map(|(v, (who, _, _))| {
			let distribution: Vec<(A, Bal)> = st
				.edges(v)
				.filter(|&e| st.w[e] > 0)
				.map(|e| (targets[st.tgt[e] as usize].clone(), st.w[e]))
				.collect();
			(!distribution.is_empty()).then_some(StakedAssignment { who, distribution })
		})
		.collect();
	let assignments = assignment_staked_to_ratio_normalized(staked)?;
	Ok(ElectionResult { winners, assignments })
}

#[cfg(test)]
pub(crate) mod tests {
	use super::{
		super::{Deadline, Start},
		*,
	};
	use polkadot_sdk::{
		sp_npos_elections::{
			BalancingConfig, ElectionScore, EvaluateSupport, assignment_ratio_to_staked_normalized,
			seq_phragmen, to_supports,
		},
		sp_runtime::Perbill,
	};
	use std::sync::Arc;

	pub(crate) type Voters = Vec<(u32, VoteWeight, Vec<u32>)>;

	/// Deterministic pseudo random numbers for test instances.
	pub(crate) struct Lcg(pub u64);
	impl Lcg {
		pub(crate) fn below(&mut self, n: u64) -> u64 {
			self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
			(self.0 >> 33) % n
		}
	}

	/// `targets` candidates `0..targets`, voters `1000..` with up to 4 votes and a few large
	/// stakes, so that winner sets differ in quality.
	pub(crate) fn random_problem(seed: u64, targets: u32, voters: u32) -> (Vec<u32>, Voters) {
		let mut rng = Lcg(seed);
		let voters = (0..voters)
			.map(|v| {
				let stake =
					if rng.below(10) == 0 { 50 + rng.below(500) } else { 1 + rng.below(40) };
				let votes =
					(0..1 + rng.below(4)).map(|_| rng.below(targets as u64) as u32).collect();
				(1000 + v, stake * 1_000_000_000_000, votes)
			})
			.collect();
		((0..targets).collect(), voters)
	}

	/// Score of a solver result, computed from its assignments like the chain does.
	pub(crate) fn score_of(
		result: &ElectionResult<u32, Perbill>,
		voters: &Voters,
	) -> ElectionScore {
		let stake_of = |who: &u32| voters.iter().find(|v| v.0 == *who).map_or(0, |v| v.1);
		let staked =
			assignment_ratio_to_staked_normalized(result.assignments.clone(), stake_of).unwrap();
		to_supports(&staked).evaluate()
	}

	fn params(work_budget: u64, threads: usize) -> Params {
		Params {
			work_budget,
			cold_work_budget: work_budget,
			threads,
			cancel: None,
			start: None,
			deadline: None,
		}
	}

	fn run(
		desired: usize,
		targets: Vec<u32>,
		voters: Voters,
		p: Params,
	) -> ElectionResult<u32, Perbill> {
		solve::<u32, Perbill>(desired, targets, voters, &p).unwrap()
	}

	#[test]
	fn balancing_spreads_each_voter_fully_and_evens_the_backings() {
		// GIVEN two voters of 10 voting for {a, b} and {b, c}, all three elected
		const UNIT: Bal = 1_000_000_000_000;
		let mut st = State::new(3, &[(10 * UNIT, vec![0, 1]), (10 * UNIT, vec![1, 2])]);
		st.elected = vec![true; 3];

		// WHEN balancing to convergence
		st.balance(FULL_BALANCE_ITERS, TOLERANCE);

		// THEN every voter gives exactly its stake, never more. The chain computes the score from
		// these numbers, a voter giving more than its stake would claim a score nobody can verify
		for v in 0..2 {
			assert_eq!(st.edges(v).map(|e| st.w[e]).sum::<Bal>(), 10 * UNIT);
		}
		assert_eq!(st.sup.iter().sum::<Bal>(), 20 * UNIT);
		// AND the backings meet at 20/3 within the tolerance, the highest minimal_stake possible
		for &s in &st.sup {
			assert!(s.abs_diff(20 * UNIT / 3) <= 2 * TOLERANCE, "{s}");
		}
	}

	#[test]
	fn balancing_one_voter_never_lowers_minimal_stake() {
		// GIVEN random states with arbitrary stake splits over the elected targets
		for seed in 0..50 {
			let (targets, voters) = random_problem(seed, 12, 60);
			let edges: Vec<(Bal, Vec<u32>)> =
				voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
			let mut st = State::new(targets.len(), &edges);
			let mut rng = Lcg(seed);
			st.elected = (0..st.n).map(|_| rng.below(3) > 0).collect();
			for v in 0..st.stake.len() {
				let elected: Vec<usize> =
					st.edges(v).filter(|&e| st.elected[st.tgt[e] as usize]).collect();
				let mut left = st.stake[v];
				for (i, &e) in elected.iter().enumerate() {
					let w = if i + 1 == elected.len() {
						left
					} else {
						left * rng.below(100) as Bal / 100
					};
					st.w[e] = w;
					st.sup[st.tgt[e] as usize] += w;
					left -= w;
				}
			}

			// WHEN each voter is balanced in turn
			let mut buf = Vec::new();
			for v in 0..st.stake.len() {
				let before = st.score().min;
				st.balance_voter(v, &mut buf);

				// THEN the lowest backing never goes down. Turning the flow into a final
				// assignment relies on this to keep the target backing the flow reached
				assert!(st.score().min >= before, "seed {seed} voter {v}");
			}
		}
	}

	#[test]
	fn beats_seq_phragmen_when_its_greedy_pick_caps_the_minimum() {
		// GIVEN a small snapshot where seq-phragmen elects {5, 2, 4}. Candidate 2 is backed by two
		// voters who also back 4, 1 and 3, so the greedy pick ends with a low minimal_stake
		let unit = 1_000_000_000_000u64;
		let targets = vec![0, 1, 2, 3, 4, 5];
		let voters: Voters = [
			(5, vec![3, 5]),
			(1, vec![5, 0, 4]),
			(38, vec![5, 4]),
			(31, vec![0, 5]),
			(24, vec![2, 4]),
			(40, vec![1, 3, 2]),
			(21, vec![1, 5]),
			(12, vec![5, 3]),
		]
		.into_iter()
		.enumerate()
		.map(|(i, (stake, votes))| (1000 + i as u32, stake * unit, votes))
		.collect();
		let phragmen = seq_phragmen::<u32, Perbill>(
			3,
			targets.clone(),
			voters.clone(),
			Some(BalancingConfig { iterations: 10, tolerance: 0 }),
		)
		.unwrap();

		// WHEN solving with max-flow-swap
		let ours = run(3, targets, voters.clone(), params(10_000, 1));

		// THEN minimal_stake is strictly higher. This gap is what loses rounds today
		let (theirs, ours) = (score_of(&phragmen, &voters), score_of(&ours, &voters));
		assert!(ours.minimal_stake > theirs.minimal_stake, "{ours:?} vs {theirs:?}");
	}

	#[test]
	fn mining_again_after_a_restart_gives_the_same_solution() {
		// GIVEN a snapshot
		let (targets, voters) = random_problem(11, 40, 300);

		// WHEN solving it twice, as a restarted miner does
		let first = run(10, targets.clone(), voters.clone(), params(10_000, 2));
		let second = run(10, targets, voters.clone(), params(10_000, 2));

		// THEN both runs give the same winners, assignments and score. A restart finds an
		// incomplete registration of ours by its score, and sends the missing pages only if the
		// re-mined score is the same
		assert_eq!(first.winners, second.winners);
		assert_eq!(first.assignments, second.assignments);
		assert_eq!(score_of(&first, &voters), score_of(&second, &voters));
	}

	fn start_of(ids: impl IntoIterator<Item = u32>, min_approval: Bal) -> Option<Arc<Start>> {
		let winners = ids.into_iter().map(|id| id.encode()).collect();
		Some(Arc::new(Start { winners, min_approval }))
	}

	#[test]
	fn start_set_gives_the_same_result_on_any_thread_count_and_after_a_restart() {
		// GIVEN a start set from a cold search with a large budget
		let (targets, voters) = random_problem(5, 40, 300);
		let cold = run(10, targets.clone(), voters.clone(), params(1_000_000, 2));
		let start = start_of(cold.winners.iter().map(|(w, _)| *w), 0);
		let from_set = |threads| {
			let p = Params { start: start.clone(), ..params(300, threads) };
			run(10, targets.clone(), voters.clone(), p)
		};

		// WHEN mining from the set with 1 thread, again with 1 thread, and with 7 threads
		let (one, again, many) = (from_set(1), from_set(1), from_set(7));

		// THEN all three are identical. A restart during the round reads the same file and must
		// submit the same solution
		assert_eq!(one.winners, again.winners);
		assert_eq!(one.assignments, again.assignments);
		assert_eq!(one.winners, many.winners);
		assert_eq!(one.assignments, many.assignments);
	}

	#[test]
	fn start_set_keeps_the_known_winners_and_fills_the_missing_seats_by_approval() {
		// GIVEN a start set with 6 winners in the snapshot and 2 unknown accounts
		let (targets, voters) = random_problem(6, 40, 300);
		let edges: Vec<(Bal, Vec<u32>)> =
			voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
		let mut st = State::new(targets.len(), &edges);
		let known: Vec<usize> = (0..st.n).filter(|&t| !st.backers[t].is_empty()).take(6).collect();

		// WHEN starting from it with 10 seats
		start_from(&mut st, &known, 10, &Budget::new(0, None));

		// THEN the 6 stay and the 4 others are the candidates with the most approval stake. The
		// search then swaps them if needed
		let mut others: Vec<usize> =
			(0..st.n).filter(|t| !known.contains(t) && !st.backers[*t].is_empty()).collect();
		others.sort_by_key(|&t| (Reverse(st.approval(t)), t));
		let mut expected: Vec<usize> =
			known.iter().copied().chain(others.into_iter().take(4)).collect();
		expected.sort_unstable();
		let elected: Vec<usize> = (0..st.n).filter(|&t| st.elected[t]).collect();
		assert_eq!(elected, expected);
	}

	#[test]
	fn winner_below_the_old_minimal_stake_is_dropped_from_the_start_set() {
		// GIVEN a start set from a cold search, and the approval stake of each of its winners
		let (targets, voters) = random_problem(9, 40, 300);
		let cold = run(10, targets.clone(), voters.clone(), params(1_000_000, 2));
		let approval = |t: u32| -> Bal {
			voters
				.iter()
				.filter(|(_, _, ts)| ts.contains(&t))
				.map(|(_, s, _)| *s as Bal)
				.sum()
		};
		let mut winners: Vec<u32> = cold.winners.iter().map(|(w, _)| *w).collect();
		winners.sort_by_key(|&w| approval(w));
		let weakest = winners[0];

		// WHEN the set claims a minimal_stake just above the approval of its weakest winner
		let p = |start| Params { start, ..params(300, 2) };
		let pruned = run(
			10,
			targets.clone(),
			voters.clone(),
			p(start_of(winners.clone(), approval(weakest) + 1)),
		);
		let without = run(10, targets, voters, p(start_of(winners[1..].to_vec(), 0)));

		// THEN the search runs as if the weakest winner was never in the set. Its voters cannot
		// give it that minimal_stake again, keeping it would cap the score of the round below the
		// last one
		assert_eq!(pruned.winners, without.winners);
		assert_eq!(pruned.assignments, without.assignments);
	}

	#[test]
	fn search_without_a_start_set_uses_the_cold_budget() {
		// GIVEN a problem and a work budget too small to win from scratch
		let (targets, voters) = random_problem(8, 40, 300);
		let small = Params { cold_work_budget: 1_000_000, ..params(30, 2) };

		// WHEN mining without a start set
		let without = run(10, targets.clone(), voters.clone(), small);

		// THEN the search gets the cold budget. The small budget is only enough from a start set
		let cold = run(10, targets, voters, params(1_000_000, 2));
		assert_eq!(without.winners, cold.winners);
		assert_eq!(without.assignments, cold.assignments);
	}

	#[test]
	fn starting_set_with_no_known_winner_is_a_cold_start() {
		// GIVEN a start set whose accounts are not in the snapshot
		let (targets, voters) = random_problem(7, 40, 300);

		// WHEN mining with it and without it
		let with = run(
			10,
			targets.clone(),
			voters.clone(),
			Params { start: start_of([999_999], 0), ..params(300, 2) },
		);
		let without = run(10, targets, voters, params(300, 2));

		// THEN both are the same cold start. A set from another chain or an emptied snapshot must
		// not leave seats unfilled
		assert_eq!(with.winners, without.winners);
		assert_eq!(with.assignments, without.assignments);
	}

	#[test]
	fn thread_count_does_not_change_the_result() {
		for (seed, budget) in [(1, 30), (2, 300), (3, 1_000_000)] {
			// GIVEN the same problem, with budgets that cut the search and one that does not
			let (targets, voters) = random_problem(seed, 40, 300);

			// WHEN solving with 1 and with 7 threads
			let one = run(10, targets.clone(), voters.clone(), params(budget, 1));
			let many = run(10, targets, voters, params(budget, 7));

			// THEN the solutions are identical. The monitor mines once per round and other
			// miners or a restart must reproduce it, so threads may only change the speed
			assert_eq!(one.winners, many.winners, "seed {seed}");
			assert_eq!(one.assignments, many.assignments, "seed {seed}");
		}
	}

	#[test]
	fn snapshot_order_does_not_change_the_result() {
		for (seed, budget) in [(4, 30), (5, 1_000_000)] {
			// GIVEN the same problem with targets, voters and votes shuffled
			let (targets, voters) = random_problem(seed, 40, 300);
			let mut rng = Lcg(seed + 100);
			let mut shuffled_targets = targets.clone();
			let mut shuffled_voters = voters.clone();
			for i in (1..shuffled_targets.len()).rev() {
				shuffled_targets.swap(i, rng.below(i as u64 + 1) as usize);
			}
			for i in (1..shuffled_voters.len()).rev() {
				shuffled_voters.swap(i, rng.below(i as u64 + 1) as usize);
			}
			shuffled_voters.iter_mut().for_each(|v| v.2.reverse());

			// WHEN solving both
			let a = run(10, targets, voters.clone(), params(budget, 2));
			let b = run(10, shuffled_targets, shuffled_voters, params(budget, 2));

			// THEN the winner set and the score are identical. Ties are broken by account hash,
			// never by the position in the snapshot
			let set = |r: &ElectionResult<u32, Perbill>| {
				let mut w: Vec<u32> = r.winners.iter().map(|w| w.0).collect();
				w.sort();
				w
			};
			assert_eq!(set(&a), set(&b), "seed {seed}");
			assert_eq!(score_of(&a, &voters), score_of(&b, &voters), "seed {seed}");
		}
	}

	#[test]
	fn small_budget_is_reported_as_used_up() {
		// GIVEN a problem where the search has work to do
		let (targets, voters) = random_problem(6, 40, 300);
		let edges: Vec<(Bal, Vec<u32>)> =
			voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
		let mut st = State::new(targets.len(), &edges);
		eliminate(&mut st, 10, &Budget::new(0, None));

		// WHEN the budget is smaller than one group of evaluations
		let mut budget = Budget::new(5, None);
		improve(&mut st, &mut budget, 2, raise_target_cap(1_000_000));

		// THEN the budget reads as used up, so the log tells the operator it limited the result
		assert!(budget.exhausted());
		assert_eq!(st.count(), 10);
	}

	#[test]
	fn converged_search_ends_before_its_budget() {
		// GIVEN a problem and a budget far above what the search needs
		let (targets, voters) = random_problem(6, 40, 300);
		let edges: Vec<(Bal, Vec<u32>)> =
			voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
		let mut st = State::new(targets.len(), &edges);
		eliminate(&mut st, 10, &Budget::new(0, None));
		let search = |budget: u64| {
			let mut st = st.clone();
			let mut b = Budget::new(budget, None);
			improve(&mut st, &mut b, 2, raise_target_cap(budget));
			(st.score(), b.left())
		};

		// WHEN searching with that budget and with twice as much
		let (score, left) = search(1_000_000);
		let (more, _) = search(2_000_000);

		// THEN the search stops once a pass improves nothing, and more budget changes nothing. The
		// budget is a ceiling, so an easy round does not cost the time of a hard one
		assert!(left > 0);
		assert_eq!(score, more);
	}

	#[test]
	fn deadline_keeps_the_best_set_reached() {
		// GIVEN a problem and a large budget
		let (targets, voters) = random_problem(10, 40, 300);
		let with = |deadline: &Deadline| {
			let p = Params { deadline: Some(deadline.clone()), ..params(1_000_000, 2) };
			run(10, targets.clone(), voters.clone(), p)
		};

		// WHEN the deadline is reached before the search starts
		let reached = Deadline::default();
		reached.reached.store(true, std::sync::atomic::Ordering::Relaxed);
		let cut = with(&reached);

		// THEN the search returns the full set it started from and says the deadline cut it. The
		// monitor submits it, unlike a cancelled search
		assert_eq!(cut.winners.len(), 10);
		assert!(reached.cut());
		let searched = run(10, targets.clone(), voters.clone(), params(1_000_000, 2));
		assert!(score_of(&searched, &voters).minimal_stake > score_of(&cut, &voters).minimal_stake);

		// AND a deadline that is never reached changes nothing, the result stays reproducible
		let never = Deadline::default();
		let full = with(&never);
		assert!(!never.cut());
		assert_eq!(full.winners, searched.winners);
		assert_eq!(full.assignments, searched.assignments);
	}

	#[test]
	fn no_winner_to_elect_ends_with_an_empty_result() {
		// GIVEN no seat to fill, or no candidate with a voter
		let (targets, voters) = random_problem(8, 10, 30);
		let unvoted: Voters = voters.iter().map(|(w, s, _)| (*w, *s, vec![])).collect();

		// WHEN solving THEN the solver returns an empty set instead of searching forever with
		// an undefined minimal_stake
		assert!(run(0, targets.clone(), voters, params(1_000, 1)).winners.is_empty());
		assert!(run(5, targets, unvoted, params(1_000, 1)).winners.is_empty());
	}

	#[test]
	fn cancelled_search_stops_at_once_and_says_so() {
		// GIVEN a problem with work to do and a large budget, cancelled
		let (targets, voters) = random_problem(9, 40, 300);
		let edges: Vec<(Bal, Vec<u32>)> =
			voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
		let mut st = State::new(targets.len(), &edges);
		let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
		let mut budget = Budget::new(1_000_000, Some(cancel.clone()));

		// WHEN running the elimination and the search
		eliminate(&mut st, 10, &budget);
		improve(&mut st, &mut budget, 2, raise_target_cap(1_000_000));

		// THEN nothing ran and the budget reports the cancellation. A cancelled search must free
		// the cores at its next step
		assert!(budget.cancelled());
		assert_eq!(budget.left(), 1_000_000);
		assert!(st.count() > 10, "the elimination should have stopped too");

		// AND the public solver ends promptly with the flag set
		let started = std::time::Instant::now();
		let p = Params { cancel: Some(cancel), ..params(1_000_000, 2) };
		solve::<u32, Perbill>(10, targets, voters, &p).unwrap();
		assert!(started.elapsed() < std::time::Duration::from_secs(5));
	}

	#[test]
	fn raise_target_cap_leaves_evaluations_to_sum_stake_swaps() {
		// GIVEN a problem where the target backing keeps rising in small steps, and a budget
		// smaller than what raising it all the way needs
		let (targets, voters) = random_problem(12, 120, 1000);
		let edges: Vec<(Bal, Vec<u32>)> =
			voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
		let mut st = State::new(targets.len(), &edges);
		eliminate(&mut st, 30, &Budget::new(0, None));
		let budget = 1_344;

		// WHEN raising the target may use the whole budget
		let mut uncapped = st.clone();
		let uncapped_swaps = improve(&mut uncapped, &mut Budget::new(budget, None), 2, u64::MAX);

		// AND WHEN it may use a quarter of it per pass
		let mut capped = st.clone();
		let capped_swaps = improve(&mut capped, &mut Budget::new(budget, None), 2, budget / 4);

		// THEN only the capped search runs sum_stake swaps, and it ends with a higher
		// minimal_stake. Near the top each step costs more evaluations for little gain, while a
		// few sum_stake swaps raise the target further. Seen on Kusama round 1713
		assert_eq!(uncapped_swaps, 0);
		assert!(capped_swaps > 0);
		assert!(capped.score().min > uncapped.score().min);
	}
}
