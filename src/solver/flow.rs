//! Raise the target backing with a max flow and winner swaps.
//!
//! Every winner of a set can reach `target_backing` if and only if a max flow, with each voter's
//! stake as its capacity, gives each winner `target_backing`. When some winners stay below it,
//! only winners that share voters with them are worth removing. The best candidate to add is the
//! one that brings the most stake those winners cannot reach.

use super::{
	Budget,
	max_flow_swap::{Bal, State},
	par_map,
};
use std::{cmp::Reverse, collections::VecDeque};

/// Candidates tried for adding per step, most stake first.
const MAX_ADDITIONS_TRIED: usize = 64;
/// Competing winners ranked for removal per step.
const MAX_REMOVALS_RANKED: usize = 256;
/// Winners tried for removal per candidate to add, the ones that leave the least stake missing
/// first.
const REMOVALS_TRIED: usize = 32;
/// Failed repairs after which raising the target ends for the pass. Near the top a failed repair
/// costs thousands of evaluations and the ones after it at smaller steps rarely succeed.
const MAX_FAILED_REPAIRS: usize = 1;
/// Swaps tried together. Fixed, so the swap kept does not depend on the thread count.
const SUM_STAKE_SWAP_GROUP: usize = 128;
/// First step of the target backing, in parts per million. Halved every time the target cannot be
/// reached. Every pass starts again from it, so a large first step repeats its failed halvings in
/// every pass.
const FIRST_STEP_PPM: Bal = 156;
/// The search stops below this step.
const LAST_STEP_PPM: Bal = 2;
/// Largest step of a free climb, a run of steps that need no swap.
const MAX_STEP_PPM: Bal = 20_000;

/// Target -> (voter, edge), plus the approval stake of every target.
pub(crate) struct Graph {
	pub be: Vec<Vec<(u32, u32)>>,
	pub approval: Vec<Bal>,
}

impl Graph {
	pub fn new(st: &State) -> Self {
		let mut be = vec![Vec::new(); st.n];
		let mut approval = vec![0; st.n];
		for v in 0..st.stake.len() {
			for e in st.off[v] as usize..st.off[v + 1] as usize {
				be[st.tgt[e] as usize].push((v as u32, e as u32));
				approval[st.tgt[e] as usize] += st.stake[v];
			}
		}
		Graph { be, approval }
	}
}

#[derive(Clone, Copy)]
enum Node {
	Target(usize),
	Voter(usize),
}

/// One entry of the explicit stack that replaces the recursive blocking flow.
#[derive(Clone, Copy)]
struct Frame {
	node: Node,
	need: Bal,
	got: Bal,
}

/// A flow from voters to the targets in `in_set`. Each target asks for at most `target_backing`.
#[derive(Clone)]
pub(crate) struct Flow<'a> {
	st: &'a State,
	g: &'a Graph,
	/// Flow per edge.
	pub f: Vec<Bal>,
	/// Flow out of each voter.
	pub used: Vec<Bal>,
	/// Flow into each target.
	pub got: Vec<Bal>,
	pub in_set: Vec<bool>,
	/// BFS levels of targets and voters, -1 = not reached.
	lc: Vec<i32>,
	lv: Vec<i32>,
	/// Current arc of targets and voters.
	pc: Vec<u32>,
	pv: Vec<u32>,
	stack: Vec<Frame>,
}

impl<'a> Flow<'a> {
	pub fn new(st: &'a State, g: &'a Graph) -> Self {
		Flow {
			st,
			g,
			f: vec![0; st.tgt.len()],
			used: vec![0; st.stake.len()],
			got: vec![0; st.n],
			in_set: vec![false; st.n],
			lc: vec![-1; st.n],
			lv: vec![-1; st.stake.len()],
			pc: vec![0; st.n],
			pv: vec![0; st.stake.len()],
			stack: Vec::new(),
		}
	}

	/// Copy the flow of `other`, which must be over the same graph.
	pub fn copy_from(&mut self, other: &Flow<'a>) {
		self.f.copy_from_slice(&other.f);
		self.used.copy_from_slice(&other.used);
		self.got.copy_from_slice(&other.got);
		self.in_set.copy_from_slice(&other.in_set);
	}

	/// Levels from `srcs` backwards through the residual graph. Returns true if a voter with
	/// unused stake is reachable. Stops after the first level with such a voter.
	fn bfs(&mut self, srcs: &[usize]) -> bool {
		let (st, g) = (self.st, self.g);
		self.lc.fill(-1);
		self.lv.fill(-1);
		let mut q = VecDeque::new();
		for &c in srcs {
			self.lc[c] = 0;
			q.push_back(c);
		}
		let mut found_level = i32::MAX;
		while let Some(x) = q.pop_front() {
			let l = self.lc[x];
			if l > found_level {
				break;
			}
			for &(v, _) in &g.be[x] {
				let v = v as usize;
				if self.lv[v] != -1 {
					continue;
				}
				self.lv[v] = l + 1;
				if self.used[v] < st.stake[v] {
					found_level = found_level.min(l);
				}
				for e in st.off[v] as usize..st.off[v + 1] as usize {
					let d = st.tgt[e] as usize;
					if self.f[e] > 0 && self.lc[d] == -1 {
						self.lc[d] = l + 2;
						q.push_back(d);
					}
				}
			}
		}
		found_level != i32::MAX
	}

	/// Every target reachable from `srcs` in the residual graph, marked in `lc`.
	fn reach(&mut self, srcs: &[usize]) {
		let (st, g) = (self.st, self.g);
		self.lc.fill(-1);
		self.lv.fill(-1);
		let mut q: Vec<usize> = srcs.to_vec();
		for &c in srcs {
			self.lc[c] = 0;
		}
		while let Some(x) = q.pop() {
			for &(v, _) in &g.be[x] {
				let v = v as usize;
				if self.lv[v] != -1 {
					continue;
				}
				self.lv[v] = 1;
				for e in st.off[v] as usize..st.off[v + 1] as usize {
					let d = st.tgt[e] as usize;
					if self.f[e] > 0 && self.lc[d] == -1 {
						self.lc[d] = 0;
						q.push(d);
					}
				}
			}
		}
	}

	/// Open a frame. A voter first gives its unused stake.
	fn push_frame(&mut self, node: Node, need: Bal) {
		let got = match node {
			Node::Target(_) => 0,
			Node::Voter(v) => {
				let take = (self.st.stake[v] - self.used[v]).min(need);
				self.used[v] += take;
				take
			},
		};
		self.stack.push(Frame { node, need, got });
	}

	/// Blocking flow step on the BFS level graph: pull up to `need` into target `c`. A target
	/// pulls from its voters on the next level. A voter gives unused stake, then moves stake away
	/// from its other targets on the next level, which pull it back from elsewhere.
	///
	/// Depth first with an explicit stack. `ret` carries the amount a finished frame got back to
	/// its parent, which applies it on its current arc.
	fn pull(&mut self, c: usize, need: Bal) -> Bal {
		let (st, g) = (self.st, self.g);
		self.stack.clear();
		self.push_frame(Node::Target(c), need);
		let mut ret: Option<Bal> = None;
		loop {
			let Some(&Frame { node, need, mut got }) = self.stack.last() else {
				return ret.unwrap_or(0);
			};
			let child = match node {
				Node::Target(x) => {
					let arcs = &g.be[x];
					let mut full = got == need;
					if let Some(r) = ret.take() {
						if r > 0 {
							self.f[arcs[self.pc[x] as usize].1 as usize] += r;
							got += r;
						}
						// A full target keeps its current arc, it may have more to give.
						full = got == need;
						if !full {
							self.pc[x] += 1;
						}
					}
					let mut child = None;
					while !full && (self.pc[x] as usize) < arcs.len() {
						let v = arcs[self.pc[x] as usize].0 as usize;
						if self.lv[v] == self.lc[x] + 1 {
							child = Some((Node::Voter(v), need - got));
							break;
						}
						self.pc[x] += 1;
					}
					child
				},
				Node::Voter(v) => {
					let first = st.off[v] as usize;
					let end = st.off[v + 1] as usize;
					let mut full = got == need;
					if let Some(r) = ret.take() {
						if r > 0 {
							self.f[first + self.pv[v] as usize] -= r;
							got += r;
						}
						full = got == need;
						if !full {
							self.pv[v] += 1;
						}
					}
					let mut child = None;
					while !full && first + (self.pv[v] as usize) < end {
						let e = first + self.pv[v] as usize;
						let d = st.tgt[e] as usize;
						if self.f[e] > 0 && self.lc[d] == self.lv[v] + 1 {
							child = Some((Node::Target(d), (need - got).min(self.f[e])));
							break;
						}
						self.pv[v] += 1;
					}
					child
				},
			};
			let top = self.stack.len() - 1;
			self.stack[top].got = got;
			match child {
				Some((node, need)) => self.push_frame(node, need),
				None => {
					self.stack.pop();
					ret = Some(got);
				},
			}
		}
	}

	/// Push as much as possible into `c`, up to `target_backing`. Other targets keep what they
	/// have.
	fn augment(&mut self, c: usize, target_backing: Bal) {
		while self.got[c] < target_backing && self.bfs(&[c]) {
			self.pc.fill(0);
			self.pv.fill(0);
			let g = self.pull(c, target_backing - self.got[c]);
			if g == 0 {
				break;
			}
			self.got[c] += g;
		}
	}

	pub fn add(&mut self, c: usize, target_backing: Bal) {
		self.in_set[c] = true;
		self.augment(c, target_backing);
	}

	pub fn remove(&mut self, c: usize) {
		for &(v, e) in &self.g.be[c] {
			self.used[v as usize] -= self.f[e as usize];
			self.f[e as usize] = 0;
		}
		self.got[c] = 0;
		self.in_set[c] = false;
	}

	fn below_target(&self, target_backing: Bal) -> Vec<usize> {
		(0..self.st.n)
			.filter(|&c| self.in_set[c] && self.got[c] < target_backing)
			.collect()
	}

	pub fn missing(&self, target_backing: Bal) -> Bal {
		(0..self.st.n)
			.filter(|&c| self.in_set[c])
			.map(|c| target_backing.saturating_sub(self.got[c]))
			.sum()
	}

	/// Max flow for the current set at `target_backing`. One BFS level graph per phase for all the
	/// winners below the target.
	pub fn fill(&mut self, target_backing: Bal) {
		loop {
			let below_target = self.below_target(target_backing);
			if below_target.is_empty() || !self.bfs(&below_target) {
				return;
			}
			self.pc.fill(0);
			self.pv.fill(0);
			let mut pushed = 0;
			for c in below_target {
				let g = self.pull(c, target_backing - self.got[c]);
				self.got[c] += g;
				pushed += g;
			}
			if pushed == 0 {
				return;
			}
		}
	}

	pub fn from_set(st: &'a State, g: &'a Graph, set: &[bool], target_backing: Bal) -> Self {
		let mut fl = Flow::new(st, g);
		// Strongest first keeps the augmenting paths short.
		let mut order: Vec<usize> = (0..st.n).filter(|&c| set[c]).collect();
		order.sort_by_key(|&c| Reverse(g.approval[c]));
		for c in order {
			fl.add(c, target_backing);
		}
		fl
	}

	/// Winners that share voters, directly or through other winners, with the ones below the
	/// target.
	fn competing_winners(&mut self, target_backing: Bal) -> Vec<usize> {
		let below_target = self.below_target(target_backing);
		self.reach(&below_target);
		(0..self.st.n).filter(|&c| self.in_set[c] && self.lc[c] != -1).collect()
	}

	/// Add `c` alone and tell which winners it could replace. See [`Fit`].
	fn fit(&mut self, c: usize, target_backing: Bal) -> Fit {
		self.add(c, target_backing);
		let short = target_backing - self.got[c];
		if short == 0 {
			return Fit { short, reachable: Vec::new(), direct: Vec::new() };
		}
		let direct = self.flow_by_target(self.g.be[c].iter().map(|&(v, _)| v as usize));
		self.reach(&[c]);
		let reachable = self.flow_by_target((0..self.st.stake.len()).filter(|&v| self.lv[v] != -1));
		Fit { short, reachable, direct }
	}

	/// Flow from `voters` to each target.
	fn flow_by_target(&self, voters: impl Iterator<Item = usize>) -> Vec<Bal> {
		let st = self.st;
		let mut by_target = vec![0; st.n];
		for v in voters {
			for e in st.off[v] as usize..st.off[v + 1] as usize {
				by_target[st.tgt[e] as usize] += self.f[e];
			}
		}
		by_target
	}

	/// Candidates outside the set whose voters have at least `target_backing` in total.
	fn candidates_that_reach(&self, target_backing: Bal) -> Vec<usize> {
		(0..self.st.n)
			.filter(|&c| !self.in_set[c] && self.g.approval[c] >= target_backing)
			.collect()
	}
}

/// A candidate added alone to a flow at `target_backing`.
struct Fit {
	/// Stake it still lacks.
	short: Bal,
	/// Per winner, the flow from the voters the candidate reaches in the residual graph. Removing
	/// the winner frees at most this much for the candidate.
	reachable: Vec<Bal>,
	/// Per winner, the flow from the candidate's own voters. Removing the winner frees at least
	/// this much for the candidate.
	direct: Vec<Bal>,
}

impl Fit {
	/// Swapping out `out` for the candidate can keep every winner at the target.
	fn can_work(&self, out: usize) -> bool {
		self.short == 0 || self.reachable[out] >= self.short
	}

	/// Swapping out `out` for the candidate keeps every winner at the target.
	fn is_sure(&self, out: usize) -> bool {
		self.short == 0 || self.direct[out] >= self.short
	}
}

/// Run `f` on a private copy of `fl` for every item. Results in item order.
fn try_on_copies<'a, T: Sync, R: Send>(
	fl: &Flow<'a>,
	items: &[T],
	threads: usize,
	f: impl Fn(&mut Flow<'a>, &T) -> R + Sync,
) -> Vec<R> {
	par_map(
		items,
		threads,
		|| fl.clone(),
		|copy, it| {
			copy.copy_from(fl);
			f(copy, it)
		},
	)
}

/// Swap winners until every winner reaches `target_backing`. `None` if no swap lowers the missing
/// stake or the budget ends.
fn repair<'a>(
	mut fl: Flow<'a>,
	target_backing: Bal,
	budget: &mut Budget,
	threads: usize,
) -> Option<Flow<'a>> {
	'step: loop {
		let missing = fl.missing(target_backing);
		if missing == 0 {
			return Some(fl);
		}
		let mut removable: Vec<usize> = fl
			.competing_winners(target_backing)
			.into_iter()
			.take(MAX_REMOVALS_RANKED)
			.collect();
		if removable.len() > REMOVALS_TRIED {
			if !budget.charge(removable.len()) {
				return None;
			}
			let mut ranked = try_on_copies(&fl, &removable, threads, |t, &w| {
				t.remove(w);
				t.fill(target_backing);
				(t.missing(target_backing), w)
			});
			ranked.sort_unstable();
			removable = ranked.into_iter().take(REMOVALS_TRIED).map(|(_, w)| w).collect();
		}
		let candidates = fl.candidates_that_reach(target_backing);
		// Stake each candidate gets when added, without taking any from the winners.
		if !budget.charge(candidates.len()) {
			return None;
		}
		let mut alone = try_on_copies(&fl, &candidates, threads, |t, &c| {
			t.add(c, target_backing);
			(t.got[c], c)
		});
		alone.sort_by_key(|&(got, c)| (Reverse(got), c));
		for &(_, c) in alone.iter().take(MAX_ADDITIONS_TRIED) {
			if !budget.charge(removable.len()) {
				return None;
			}
			let best = try_on_copies(&fl, &removable, threads, |t, &w| {
				t.remove(w);
				t.add(c, target_backing);
				t.fill(target_backing);
				(t.missing(target_backing), w)
			})
			.into_iter()
			.min();
			if let Some((after, w)) = best &&
				after < missing
			{
				fl.remove(w);
				fl.add(c, target_backing);
				fl.fill(target_backing);
				continue 'step;
			}
		}
		return None;
	}
}

/// Raise the target backing of the winner set `set`, which reaches `start`. Returns the flow at the
/// highest target reached, and that target.
///
/// While every winner reaches the next step without a swap, the step doubles. Such steps cost no
/// evaluation. Once a step needs swaps, it is halved after each failure, until
/// [`MAX_FAILED_REPAIRS`] repairs failed.
pub(crate) fn raise_target<'a>(
	st: &'a State,
	g: &'a Graph,
	set: &[bool],
	start: Bal,
	budget: &mut Budget,
	threads: usize,
) -> (Flow<'a>, Bal) {
	let mut target_backing = start;
	let mut best = Flow::from_set(st, g, set, target_backing);
	if best.missing(target_backing) != 0 {
		// Not expected: `start` is the lowest backing of a stake split of this set.
		return (best, target_backing);
	}
	let mut step = FIRST_STEP_PPM;
	let mut failed_repairs = 0;
	while step >= LAST_STEP_PPM && failed_repairs < MAX_FAILED_REPAIRS && !budget.exhausted() {
		let next = target_backing + (target_backing / 1_000_000 * step).max(1);
		let mut fl = best.clone();
		fl.fill(next);
		if fl.missing(next) == 0 {
			best = fl;
			target_backing = next;
			step = (step * 2).min(MAX_STEP_PPM);
			continue;
		}
		if step > FIRST_STEP_PPM {
			step /= 2;
			continue;
		}
		match repair(fl, next, budget, threads) {
			Some(fl) => {
				best = fl;
				target_backing = next;
			},
			None => {
				failed_repairs += 1;
				step /= 2;
			},
		}
	}
	(best, target_backing)
}

/// Swaps that raise `sum_stake` while every winner still reaches `target_backing`. Swaps that
/// cannot work are dropped without an evaluation. A swap that is sure to work is taken without one.
pub(crate) fn sum_stake_swaps(
	fl: &mut Flow,
	target_backing: Bal,
	budget: &mut Budget,
	threads: usize,
) -> usize {
	let st = fl.st;
	let mut swaps = 0;
	loop {
		let gain: Vec<(usize, Bal)> = fl
			.candidates_that_reach(target_backing)
			.into_iter()
			.map(|c| (c, st.stake_gained(&fl.in_set, c)))
			.collect();
		let loss: Vec<(usize, Bal)> = (0..st.n)
			.filter(|&t| fl.in_set[t])
			.map(|t| (t, st.stake_lost(&fl.in_set, t)))
			.collect();
		let mut pairs: Vec<(Reverse<Bal>, usize, usize)> = gain
			.iter()
			.flat_map(|&(c, g)| {
				loss.iter()
					.filter(move |&&(_, l)| g > l)
					.map(move |&(t, l)| (Reverse(g - l), c, t))
			})
			.collect();
		pairs.sort_unstable();
		let mut candidates: Vec<usize> = pairs.iter().map(|&(_, c, _)| c).collect();
		candidates.sort_unstable();
		candidates.dedup();
		if candidates.is_empty() || !budget.charge(candidates.len()) {
			return swaps;
		}
		let fits = try_on_copies(fl, &candidates, threads, |t, &c| t.fit(c, target_backing));
		let fit =
			|c: usize| &fits[candidates.binary_search(&c).expect("every candidate has a fit")];
		pairs.retain(|&(_, c, out)| fit(c).can_work(out));
		if let Some(&(_, c, out)) = pairs.iter().find(|&&(_, c, out)| fit(c).is_sure(out)) {
			fl.remove(out);
			fl.add(c, target_backing);
			fl.fill(target_backing);
			debug_assert_eq!(fl.missing(target_backing), 0, "a sure swap reaches the target");
			swaps += 1;
			continue;
		}
		let mut accepted = None;
		for group in pairs.chunks(SUM_STAKE_SWAP_GROUP) {
			if !budget.charge(group.len()) {
				return swaps;
			}
			let base = &*fl;
			accepted = try_on_copies(base, group, threads, |t, &(_, c, out)| {
				t.remove(out);
				t.add(c, target_backing);
				t.fill(target_backing);
				t.missing(target_backing) == 0
			})
			.into_iter()
			.position(|ok| ok)
			.map(|i| group[i]);
			if accepted.is_some() {
				break;
			}
		}
		let Some((_, c, out)) = accepted else { return swaps };
		fl.remove(out);
		fl.add(c, target_backing);
		fl.fill(target_backing);
		swaps += 1;
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::solver::max_flow_swap::{
		flow_to_state,
		tests::{Lcg, random_problem},
	};

	fn state(seed: u64, targets: u32, voters: u32) -> State {
		let (_, voters) = random_problem(seed, targets, voters);
		let edges: Vec<(Bal, Vec<u32>)> =
			voters.iter().map(|(_, s, ts)| (*s as Bal, ts.clone())).collect();
		State::new(targets as usize, &edges)
	}

	/// Reference max flow from petgraph: source -> voter at its stake, voter -> winner, winner ->
	/// sink at `target_backing`.
	fn reference_max_flow(st: &State, set: &[bool], target_backing: Bal) -> Bal {
		let mut net = petgraph::Graph::<(), Bal>::new();
		let (source, sink) = (net.add_node(()), net.add_node(()));
		let winners: Vec<_> = (0..st.n).map(|_| net.add_node(())).collect();
		for c in (0..st.n).filter(|&c| set[c]) {
			net.add_edge(winners[c], sink, target_backing);
		}
		for v in 0..st.stake.len() {
			let voter = net.add_node(());
			net.add_edge(source, voter, st.stake[v]);
			for c in (st.off[v]..st.off[v + 1])
				.map(|e| st.tgt[e as usize] as usize)
				.filter(|&c| set[c])
			{
				net.add_edge(voter, winners[c], st.stake[v]);
			}
		}
		petgraph::algo::dinics(&net, source, sink).0
	}

	#[test]
	fn flow_is_a_maximum_flow_within_the_capacities() {
		for seed in 0..100 {
			// GIVEN a random winner set and target backing
			let st = state(seed, 100, 1000);
			let g = Graph::new(&st);
			let mut rng = Lcg(seed);
			let set: Vec<bool> = (0..st.n).map(|_| rng.below(2) == 0).collect();
			let members: Vec<usize> = (0..st.n).filter(|&c| set[c]).collect();
			let target_backing = (1 + rng.below(1000)) as Bal * 1_000_000_000_000;

			// WHEN filling the flow
			let mut fl = Flow::from_set(&st, &g, &set, target_backing);
			fl.fill(target_backing);

			// THEN no voter gives more than its stake, no winner gets more than the target, and the
			// flow equals the reference max flow. The search relies on the missing stake to tell a
			// target it can reach from one it cannot
			for v in 0..st.stake.len() {
				let out: Bal = (st.off[v]..st.off[v + 1]).map(|e| fl.f[e as usize]).sum();
				assert_eq!(out, fl.used[v]);
				assert!(fl.used[v] <= st.stake[v]);
			}
			let total: Bal = members.iter().map(|&c| fl.got[c]).sum();
			assert!(members.iter().all(|&c| fl.got[c] <= target_backing));
			assert_eq!(total, reference_max_flow(&st, &set, target_backing), "seed {seed}");
			assert_eq!(fl.missing(target_backing), members.len() as Bal * target_backing - total);
		}
	}

	#[test]
	fn nothing_missing_gives_every_winner_the_target() {
		for seed in 0..40 {
			// GIVEN a winner set and the highest target backing at which no stake is missing
			let base = state(seed, 10, 40);
			let g = Graph::new(&base);
			let set: Vec<bool> = (0..base.n).map(|c| g.approval[c] > 0 && c % 2 == 0).collect();
			let filled = |target_backing| {
				let mut fl = Flow::from_set(&base, &g, &set, target_backing);
				fl.fill(target_backing);
				fl
			};
			let (mut lo, mut hi) = (0, g.approval.iter().sum::<Bal>() + 1);
			while hi - lo > 1 {
				let mid = lo + (hi - lo) / 2;
				if filled(mid).missing(mid) == 0 { lo = mid } else { hi = mid }
			}

			// WHEN copying the flow into the state and balancing
			let mut st = base.clone();
			flow_to_state(&filled(lo), &mut st);

			// THEN every winner has at least that target. The flow decides whether a target is
			// reachable, so a target it accepts must hold in the solution
			assert!((0..st.n).filter(|&c| set[c]).all(|c| st.sup[c] >= lo), "seed {seed}");
		}
	}

	#[test]
	fn swap_filter_drops_only_swaps_that_fail_and_sure_swaps_work() {
		let (mut sure, mut dropped, mut kept) = (0, 0, 0);
		for seed in 0..20 {
			// GIVEN a winner set filled at the highest target where nothing is missing
			let st = state(seed, 30, 200);
			let g = Graph::new(&st);
			let set: Vec<bool> = (0..st.n).map(|c| g.approval[c] > 0 && c % 3 == 0).collect();
			let filled = |target_backing| {
				let mut fl = Flow::from_set(&st, &g, &set, target_backing);
				fl.fill(target_backing);
				fl
			};
			let (mut lo, mut hi) = (0, g.approval.iter().sum::<Bal>() + 1);
			while hi - lo > 1 {
				let mid = lo + (hi - lo) / 2;
				if filled(mid).missing(mid) == 0 { lo = mid } else { hi = mid }
			}
			let fl = filled(lo);

			// WHEN checking every swap of a winner for a candidate against its evaluation
			for c in (0..st.n).filter(|&c| !set[c] && g.approval[c] > 0) {
				let fit = fl.clone().fit(c, lo);
				for out in (0..st.n).filter(|&t| set[t]) {
					let mut t = fl.clone();
					t.remove(out);
					t.add(c, lo);
					t.fill(lo);
					let works = t.missing(lo) == 0;

					// THEN a swap the filter drops never works and a sure swap always does. The
					// search skips the evaluation of both
					assert!(fit.can_work(out) || !works, "seed {seed}: dropped a working swap");
					assert!(!fit.is_sure(out) || works, "seed {seed}: a sure swap failed");
					sure += usize::from(fit.is_sure(out));
					dropped += usize::from(!fit.can_work(out));
					kept += usize::from(fit.can_work(out) && !fit.is_sure(out));
				}
			}
		}
		// AND every kind of swap shows up, so the checks above are not empty
		assert!(sure > 0 && dropped > 0 && kept > 0, "{sure} {dropped} {kept}");
	}

	#[test]
	fn winner_with_approval_below_the_target_leaves_stake_missing() {
		// GIVEN a winner whose voters together have less stake than `target_backing`
		let st = state(3, 8, 25);
		let g = Graph::new(&st);
		let weak = (0..st.n).filter(|&c| g.approval[c] > 0).min_by_key(|&c| g.approval[c]).unwrap();
		let target_backing = g.approval[weak] + 1;
		let set: Vec<bool> = (0..st.n).map(|c| c == weak).collect();

		// WHEN filling the flow at `target_backing`
		let mut fl = Flow::from_set(&st, &g, &set, target_backing);
		fl.fill(target_backing);

		// THEN some stake is missing, so this target is never accepted
		assert!(fl.missing(target_backing) > 0);
	}
}
