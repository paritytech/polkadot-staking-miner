//! Fix the `PerU16` rounding of a mined solution. Raise its `minimal_stake` by moving ratio parts
//! between the targets of one voter.
//!
//! The verifier turns each voter's `PerU16` ratios into stake with `into_staked` and
//! `try_normalize`, which loses up to one planck per edge. This module uses the same arithmetic,
//! and the final score comes from `check_feasibility`, so the claimed score is the one the chain
//! computes.

use super::max_flow_swap::hash_key;
use crate::{
	commands::multi_block::types::{TargetSnapshotPageOf, VoterSnapshotPageOf},
	error::Error,
	prelude::AccountId,
};
use polkadot_sdk::{
	frame_election_provider_support::{NposSolution, PerThing128},
	frame_support::BoundedVec,
	pallet_election_provider_multi_block::{
		types::PagedRawSolution,
		unsigned::miner::{BaseMiner as Miner, MinerConfig, PageSupportsOfMiner},
	},
	sp_npos_elections::{Assignment, ElectionScore, EvaluateSupport, ExtendedBalance, Support},
	sp_runtime::PerThing,
};
use std::collections::BTreeMap;

type Accuracy<T> = <<T as MinerConfig>::Solution as NposSolution>::Accuracy;

/// How many targets deep a move may first raise the target it takes stake from.
const MAX_DEPTH: usize = 3;
/// Indirect moves tried when no direct move is possible.
const MAX_INDIRECT_TRIES: usize = 6;
/// Safety cap. Every move raises a lowest winner without lowering any other to the current
/// minimum, so the loop ends on its own long before this.
const MAX_MOVES: usize = 100_000;

/// Stake per target of a voter, as the verifier computes it. `None` if it cannot be normalised.
fn staked<P: PerThing128>(stake: u128, dist: &[(u32, P)]) -> Option<Vec<u128>> {
	let mut s = Assignment { who: 0u32, distribution: dist.to_vec() }.into_staked(stake);
	s.try_normalize(stake).ok()?;
	Some(s.distribution.into_iter().map(|(_, w)| w).collect())
}

fn parts<P: PerThing128>(p: &P) -> u128 {
	p.deconstruct().into()
}

struct Voter<P> {
	page: usize,
	who: AccountId,
	stake: u128,
	/// Target index in the snapshot and ratio.
	dist: Vec<(u32, P)>,
	staked: Vec<u128>,
}

/// A possible move of `units` ratio parts of voter `voter`, from the target at position `from` to
/// the one at position `to`.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Move {
	/// The target giving stake stays above the current minimum.
	direct: bool,
	/// If direct, the margin above the minimum afterwards. Else minus what the target giving stake
	/// lacks.
	gain: i128,
	voter: usize,
	from: usize,
	to: usize,
	units: u128,
}

/// Undo entry with the voter, its old ratios and its old stake split.
type Undo<P> = (usize, Vec<(u32, P)>, Vec<u128>);

struct Rounding<P> {
	voters: Vec<Voter<P>>,
	sup: Vec<u128>,
	backers: Vec<Vec<u32>>,
	accuracy: u128,
	log: Vec<Undo<P>>,
}

impl<P: PerThing128> Rounding<P> {
	fn apply(&mut self, vi: usize, dist: Vec<(u32, P)>) -> bool {
		let Some(new) = staked(self.voters[vi].stake, &dist) else { return false };
		let v = &mut self.voters[vi];
		for (j, (t, _)) in dist.iter().enumerate() {
			self.sup[*t as usize] = self.sup[*t as usize] - v.staked[j] + new[j];
		}
		let old = std::mem::replace(&mut v.dist, dist);
		let old_staked = std::mem::replace(&mut v.staked, new);
		self.log.push((vi, old, old_staked));
		true
	}

	fn rollback(&mut self, to: usize) {
		while self.log.len() > to {
			let Some((vi, dist, old)) = self.log.pop() else { return };
			let v = &mut self.voters[vi];
			for (j, (t, _)) in dist.iter().enumerate() {
				self.sup[*t as usize] = self.sup[*t as usize] - v.staked[j] + old[j];
			}
			v.dist = dist;
			v.staked = old;
		}
	}

	fn moves(&self, t: usize, minimum: u128, depth: usize) -> Vec<Move> {
		let need = (minimum + 1).saturating_sub(self.sup[t]).max(1);
		let mut moves = Vec::new();
		for &vi in &self.backers[t] {
			let vi = vi as usize;
			let v = &self.voters[vi];
			let Some(to) = v.dist.iter().position(|(x, _)| *x as usize == t) else {
				continue;
			};
			// Stake per ratio unit.
			let q = (v.stake / self.accuracy).max(1);
			let k_min = need.div_ceil(q);
			for (from, (d, p)) in v.dist.iter().enumerate() {
				let sd = self.sup[*d as usize];
				if from == to || parts(p) < k_min + 1 || sd <= minimum {
					continue;
				}
				let room = (sd - minimum - 1) / q;
				if room >= k_min {
					let gap = sd.saturating_sub(self.sup[t]);
					let units = (gap / (2 * q)).max(k_min).min(room).min(parts(p) - 1);
					let gain = (self.sup[t] + units * q).min(sd - units * q) - minimum;
					moves.push(Move {
						direct: true,
						gain: gain as i128,
						voter: vi,
						from,
						to,
						units,
					});
				} else if depth > 0 {
					let short = (minimum + 1 + k_min * q).saturating_sub(sd);
					moves.push(Move {
						direct: false,
						gain: -(short as i128),
						voter: vi,
						from,
						to,
						units: k_min,
					});
				}
			}
		}
		moves.sort_unstable_by(|a, b| b.cmp(a));
		moves
	}

	/// Bring `t` above `minimum` without leaving any other target at or below it. A target giving
	/// stake that would fall to the minimum is raised the same way first, up to `depth` targets
	/// deep.
	fn raise(&mut self, t: usize, minimum: u128, depth: usize) -> bool {
		let mut indirect_tries = 0;
		for m in self.moves(t, minimum, depth) {
			if !m.direct {
				indirect_tries += 1;
				if indirect_tries > MAX_INDIRECT_TRIES {
					break;
				}
			}
			let mark = self.log.len();
			let mut dist = self.voters[m.voter].dist.clone();
			let from = dist[m.from].0 as usize;
			dist[m.from].1 = P::from_rational(parts(&dist[m.from].1) - m.units, self.accuracy);
			dist[m.to].1 = P::from_rational(parts(&dist[m.to].1) + m.units, self.accuracy);
			let before: Vec<u128> = dist.iter().map(|(x, _)| self.sup[*x as usize]).collect();
			if !self.apply(m.voter, dist) {
				continue;
			}
			// Normalisation may move a planck between the voter's other targets. None of them may
			// end at the minimum because of this move.
			let others_ok = self.voters[m.voter].dist.iter().zip(&before).all(|((x, _), old)| {
				let s = self.sup[*x as usize];
				*x as usize == from || s > minimum || s >= *old
			});
			if others_ok &&
				(self.sup[from] > minimum || (depth > 0 && self.raise(from, minimum, depth - 1))) &&
				self.sup[t] > minimum
			{
				return true;
			}
			self.rollback(mark);
		}
		false
	}
}

/// Score of a solution exactly as the verifier computes it, from its per-page supports.
pub(crate) fn compute_score<T: MinerConfig>(
	supports: Vec<PageSupportsOfMiner<T>>,
) -> ElectionScore {
	let mut total: BTreeMap<T::AccountId, ExtendedBalance> = BTreeMap::new();
	supports.into_iter().flat_map(|x| x.0).for_each(|(who, support)| {
		let backing = total.entry(who).or_default();
		*backing = backing.saturating_add(support.total);
	});
	let supports: Vec<(T::AccountId, Support<T::AccountId>)> = total
		.into_iter()
		.map(|(who, total)| (who, Support { total, ..Default::default() }))
		.collect();
	supports.evaluate()
}

/// Fix the rounding of `solution`. Returns the fixed solution with the verifier's score, or
/// `solution` unchanged if the fix did not improve its score.
pub fn fix_rounding<T>(
	solution: PagedRawSolution<T>,
	voter_pages: &BoundedVec<VoterSnapshotPageOf<T>, T::Pages>,
	targets: &TargetSnapshotPageOf<T>,
	desired_targets: u32,
) -> Result<PagedRawSolution<T>, Error>
where
	T: MinerConfig<AccountId = AccountId>,
{
	let err = |e: String| Error::Other(format!("fix rounding: {e}"));
	let accuracy: u128 = Accuracy::<T>::ACCURACY.into();
	let target_index: BTreeMap<&AccountId, u32> =
		targets.iter().enumerate().map(|(i, t)| (t, i as u32)).collect();

	let mut voters: Vec<Voter<Accuracy<T>>> = Vec::new();
	for (page, sol) in solution.solution_pages.iter().enumerate() {
		let page_voters =
			voter_pages.get(page).ok_or_else(|| err(format!("no voter page {page}")))?;
		let stake_of: BTreeMap<&AccountId, u64> = page_voters.iter().map(|v| (&v.0, v.1)).collect();
		let assignments = sol
			.clone()
			.into_assignment(
				|i| page_voters.get(i.try_into().ok()?).map(|v| v.0.clone()),
				|i| targets.get(i.try_into().ok()?).cloned(),
			)
			.map_err(|e| err(format!("{e:?}")))?;
		for a in assignments {
			let stake = *stake_of.get(&a.who).ok_or_else(|| err("unknown voter".into()))? as u128;
			let dist = a
				.distribution
				.iter()
				.map(|(t, p)| target_index.get(t).map(|i| (*i, *p)))
				.collect::<Option<Vec<_>>>()
				.ok_or_else(|| err("unknown target".into()))?;
			let staked = staked(stake, &dist).ok_or_else(|| err("cannot normalise".into()))?;
			voters.push(Voter { page, who: a.who, stake, dist, staked });
		}
	}
	// Sorted by account hash, so ties do not depend on the snapshot order.
	voters.sort_by_cached_key(|v| hash_key(&v.who));
	let rank: Vec<(u64, AccountId)> = targets.iter().map(hash_key).collect();

	let n = targets.len();
	let mut sup = vec![0u128; n];
	let mut backers: Vec<Vec<u32>> = vec![Vec::new(); n];
	for (i, v) in voters.iter().enumerate() {
		for (j, (t, _)) in v.dist.iter().enumerate() {
			sup[*t as usize] += v.staked[j];
			backers[*t as usize].push(i as u32);
		}
	}
	let winners: Vec<usize> = (0..n).filter(|&t| !backers[t].is_empty()).collect();
	let mut rounding = Rounding { voters, sup, backers, accuracy, log: Vec::new() };
	let mut moves = 0;
	while moves < MAX_MOVES {
		let Some(&m) = winners.iter().min_by_key(|&&t| (rounding.sup[t], &rank[t])) else { break };
		let minimum = rounding.sup[m];
		if !rounding.raise(m, minimum, MAX_DEPTH) {
			break;
		}
		rounding.log.clear();
		moves += 1;
	}

	let mut fixed = solution.clone();
	for (page, page_solution) in fixed.solution_pages.iter_mut().enumerate() {
		let Some(page_voters) = voter_pages.get(page) else { continue };
		let voter_index: BTreeMap<&AccountId, usize> =
			page_voters.iter().enumerate().map(|(i, v)| (&v.0, i)).collect();
		let assignments: Vec<Assignment<AccountId, Accuracy<T>>> = rounding
			.voters
			.iter()
			.filter(|v| v.page == page)
			.map(|v| Assignment {
				who: v.who.clone(),
				distribution: v
					.dist
					.iter()
					.map(|(t, p)| (targets[*t as usize].clone(), *p))
					.collect(),
			})
			.collect();
		*page_solution = <T::Solution as NposSolution>::from_assignment(
			&assignments,
			|w| voter_index.get(w).and_then(|i| (*i).try_into().ok()),
			|t| target_index.get(t).and_then(|i| (*i as usize).try_into().ok()),
		)
		.map_err(|e| err(format!("{e:?}")))?;
	}
	let supports = Miner::<T>::check_feasibility(&fixed, voter_pages, targets, desired_targets)
		.map_err(|e| Error::Feasibility(format!("{e:?}")))?;
	fixed.score = compute_score::<T>(supports);

	log::info!(
		target: crate::prelude::LOG_TARGET,
		"max-flow-swap rounding fix: {moves} moves, minimal_stake {} -> {}",
		solution.score.minimal_stake,
		fixed.score.minimal_stake,
	);
	Ok(if fixed.score > solution.score { fixed } else { solution })
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{prelude::Hash, solver::max_flow_swap::tests::Lcg};
	use polkadot_sdk::{
		frame_election_provider_support::{self, SequentialPhragmen},
		frame_support,
		pallet_election_provider_multi_block::unsigned::miner::MineInput,
		sp_runtime::{PerU16, Perbill, traits::ConstU32},
	};

	frame_election_provider_support::generate_solution_type!(
		#[compact]
		pub struct TestSolution::<
			VoterIndex = u32,
			TargetIndex = u16,
			Accuracy = PerU16,
			MaxVoters = ConstU32::<100>
		>(16)
	);

	struct TestConfig;

	impl MinerConfig for TestConfig {
		type AccountId = AccountId;
		type Solution = TestSolution;
		type Solver = SequentialPhragmen<AccountId, Perbill, ()>;
		type Pages = ConstU32<2>;
		type MaxVotesPerVoter = ConstU32<16>;
		type MaxWinnersPerPage = ConstU32<20>;
		type MaxBackersPerWinner = ConstU32<100>;
		type MaxBackersPerWinnerFinal = ConstU32<{ u32::MAX }>;
		type VoterSnapshotPerBlock = ConstU32<100>;
		type TargetSnapshotPerBlock = ConstU32<100>;
		type MaxLength = ConstU32<{ 1024 * 1024 }>;
		type Hash = Hash;
	}

	const DESIRED: u32 = 10;

	fn account(i: u32) -> AccountId {
		let mut raw = [0u8; 32];
		raw[..4].copy_from_slice(&i.to_le_bytes());
		AccountId::from(raw)
	}

	/// 30 candidates, two pages of 80 voters with uneven stakes, mined by seq-phragmen.
	fn mined() -> (
		PagedRawSolution<TestConfig>,
		BoundedVec<VoterSnapshotPageOf<TestConfig>, ConstU32<2>>,
		TargetSnapshotPageOf<TestConfig>,
	) {
		let mut rng = Lcg(7);
		let targets: TargetSnapshotPageOf<TestConfig> =
			BoundedVec::truncate_from((0..30).map(account).collect());
		let page = |p: u32, rng: &mut Lcg| -> VoterSnapshotPageOf<TestConfig> {
			BoundedVec::truncate_from(
				(0..80)
					.map(|v| {
						let n_votes = 1 + rng.below(4);
						let votes: Vec<_> =
							(0..n_votes).map(|_| account(rng.below(30) as u32)).collect();
						let stake = 1_000_000_000_000 + rng.below(1_000) * 7_777_777_777;
						(account(1000 + p * 100 + v), stake, BoundedVec::truncate_from(votes))
					})
					.collect(),
			)
		};
		let voter_pages = BoundedVec::truncate_from(vec![page(0, &mut rng), page(1, &mut rng)]);
		let solution = Miner::<TestConfig>::mine_solution(MineInput {
			desired_targets: DESIRED,
			all_targets: targets.clone(),
			voter_pages: voter_pages.clone(),
			pages: 2,
			do_reduce: false,
			round: 0,
		})
		.unwrap();
		(solution, voter_pages, targets)
	}

	fn score_from_verifier(
		solution: &PagedRawSolution<TestConfig>,
		voter_pages: &BoundedVec<VoterSnapshotPageOf<TestConfig>, ConstU32<2>>,
		targets: &TargetSnapshotPageOf<TestConfig>,
	) -> ElectionScore {
		compute_score::<TestConfig>(
			Miner::<TestConfig>::check_feasibility(solution, voter_pages, targets, DESIRED)
				.unwrap(),
		)
	}

	#[test]
	fn claimed_score_is_the_verifier_score_and_not_worse() {
		// GIVEN a mined compact solution
		let (original, voter_pages, targets) = mined();
		assert_eq!(score_from_verifier(&original, &voter_pages, &targets), original.score);

		// WHEN fixing its rounding
		let fixed = fix_rounding(original.clone(), &voter_pages, &targets, DESIRED).unwrap();

		// THEN every page still passes feasibility and the claimed score is exactly what the
		// verifier computes. A wrong claimed score is slashed
		assert_eq!(score_from_verifier(&fixed, &voter_pages, &targets), fixed.score);
		// AND the fix recovered some of the rounding loss, never made it worse
		assert!(fixed.score > original.score, "{:?} vs {:?}", fixed.score, original.score);
	}

	#[test]
	fn fixing_rounding_again_gives_the_same_solution() {
		// GIVEN a mined compact solution
		let (original, voter_pages, targets) = mined();

		// WHEN fixing its rounding twice, as a restarted miner does
		let first = fix_rounding(original.clone(), &voter_pages, &targets, DESIRED).unwrap();
		let second = fix_rounding(original, &voter_pages, &targets, DESIRED).unwrap();

		// THEN the claimed score and the pages are the same. A restart completes an incomplete
		// registration of ours only if the re-mined score matches it
		assert_eq!(first.score, second.score);
		assert_eq!(first.solution_pages, second.solution_pages);
	}

	#[test]
	fn moved_ratios_still_sum_to_one_and_stay_positive() {
		// GIVEN a mined compact solution
		let (original, voter_pages, targets) = mined();

		// WHEN fixing its rounding
		let fixed = fix_rounding(original.clone(), &voter_pages, &targets, DESIRED).unwrap();

		// THEN every voter keeps its targets, with ratios that sum to one and none zero. The
		// compact encoding stores the last ratio implicitly, a wrong sum would change it silently
		let decode = |s: &PagedRawSolution<TestConfig>, page: usize| {
			let pv = &voter_pages[page];
			let mut a = s.solution_pages[page]
				.clone()
				.into_assignment(
					|i| pv.get(i as usize).map(|v| v.0.clone()),
					|i| targets.get(i as usize).cloned(),
				)
				.unwrap();
			a.sort_by(|x, y| x.who.cmp(&y.who));
			a
		};
		let accuracy = parts(&PerU16::one());
		let mut changed = 0;
		for page in 0..2 {
			for (before, after) in decode(&original, page).iter().zip(decode(&fixed, page)) {
				assert_eq!(before.who, after.who);
				let targets_of = |a: &Assignment<AccountId, PerU16>| {
					let mut t: Vec<_> = a.distribution.iter().map(|d| d.0.clone()).collect();
					t.sort();
					t
				};
				assert_eq!(targets_of(before), targets_of(&after));
				assert_eq!(after.distribution.iter().map(|d| parts(&d.1)).sum::<u128>(), accuracy);
				assert!(after.distribution.iter().all(|d| parts(&d.1) > 0));
				changed += usize::from(before.distribution != after.distribution);
			}
		}
		assert!(changed > 0, "the fix moved nothing, the test checks nothing");
	}
}
