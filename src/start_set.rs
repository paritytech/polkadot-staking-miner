//! Start set of `max-flow-swap`: our winners of an earlier round, saved to disk.
//!
//! The search of a round starts from these winners instead of the elimination, so a small budget
//! is enough. The file holds the account IDs and the score they reached. The stake split is
//! computed again from the snapshot.

use crate::{error::Error, prelude::AccountId, solver::Start};
use codec::Encode;
use serde::{Deserialize, Serialize};
use std::{
	path::{Path, PathBuf},
	sync::Arc,
};

/// A start set and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartSet {
	/// Genesis hash of the chain, hex.
	pub genesis_hash: String,
	/// The election round it was mined in.
	pub round: u32,
	/// `minimal_stake` of the solution. A winner whose voters have less stake than this in a
	/// later snapshot cannot reach it again and is dropped from the set.
	pub minimal_stake: u128,
	pub winners: Vec<AccountId>,
}

impl StartSet {
	/// Read a set from `path`. `None`, with the reason logged, if the file is missing or
	/// unreadable.
	pub fn read(path: &Path) -> Option<Self> {
		let read = std::fs::read(path)
			.map_err(|e| e.to_string())
			.and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()));
		match read {
			Ok(set) => Some(set),
			Err(e) => {
				log::info!(target: crate::prelude::LOG_TARGET, "No start set from {}: {e}", path.display());
				None
			},
		}
	}

	/// Write the set to `path`. Writes a temporary file and renames it, so a reader never sees a
	/// partial file.
	pub fn write(&self, path: &Path) -> Result<(), Error> {
		let tmp = path.with_extension("tmp");
		let json = serde_json::to_vec_pretty(self)
			.map_err(|e| Error::Other(format!("Failed to encode the start set: {e}")))?;
		std::fs::write(&tmp, json)
			.and_then(|()| std::fs::rename(&tmp, path))
			.map_err(|e| Error::Other(format!("Failed to write {}: {e}", path.display())))
	}

	/// The winners as the solver takes them, if the set is from this chain and an earlier round.
	pub fn for_round(&self, genesis_hash: &str, round: u32) -> Option<Arc<Start>> {
		if self.genesis_hash != genesis_hash || self.round >= round {
			log::info!(
				target: crate::prelude::LOG_TARGET,
				"Start set of round {} of chain {} is not for round {round} of {genesis_hash}, ignored",
				self.round,
				self.genesis_hash,
			);
			return None;
		}
		Some(Arc::new(Start {
			winners: self.winners.iter().map(|w| w.encode()).collect(),
			min_approval: self.minimal_stake,
		}))
	}
}

/// Start sets of the monitor across rounds.
///
/// The set of a round is what the file holds when the round is mined. The winners of that round
/// stay in memory until the round is over, then go to the file. So the file never changes between
/// mining a round and the end of that round, and a restart in the middle of a round mines with the
/// same set as before. A round mined too late to submit still gives the set of the next round.
pub struct StartSets {
	path: Option<PathBuf>,
	/// Our winners of the last round mined, not written yet.
	pending: Option<StartSet>,
}

impl StartSets {
	/// `path` is `None` when no start set is used.
	pub fn new(path: Option<PathBuf>) -> Self {
		StartSets { path, pending: None }
	}

	/// The round is over: write its winners, if any.
	pub fn round_over(&mut self) {
		if let (Some(path), Some(set)) = (&self.path, self.pending.take()) {
			match set.write(path) {
				Ok(()) => log::info!(
					target: crate::prelude::LOG_TARGET,
					"Start set of round {} saved to {}",
					set.round,
					path.display()
				),
				Err(e) => log::warn!(target: crate::prelude::LOG_TARGET, "{e}"),
			}
		}
	}

	/// The start set for mining `round`.
	pub fn for_round(&mut self, genesis_hash: &str, round: u32) -> Option<Arc<Start>> {
		// The end of the last round may have gone unnoticed, for example after a reconnection.
		if self.pending.as_ref().is_some_and(|set| set.round < round) {
			self.round_over();
		}
		StartSet::read(self.path.as_deref()?)?.for_round(genesis_hash, round)
	}

	/// Our winners of a round, in time to submit or not.
	pub fn mined(&mut self, set: StartSet) {
		if self.path.is_some() {
			self.pending = Some(set);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn set(round: u32, first: u8) -> StartSet {
		StartSet {
			genesis_hash: "0x01".into(),
			round,
			minimal_stake: 5,
			winners: vec![AccountId::new([first; 32]), AccountId::new([first + 1; 32])],
		}
	}

	#[test]
	fn written_set_reads_back_the_same() {
		// GIVEN a start set written to disk
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("start.json");
		set(7, 1).write(&path).unwrap();

		// WHEN reading it back
		let read = StartSet::read(&path);

		// THEN it is the same set. A restart mines the same solution only if it gets the same set
		assert_eq!(read, Some(set(7, 1)));
	}

	#[test]
	fn set_is_used_only_for_a_later_round_of_its_chain() {
		// GIVEN a set mined in round 7 of chain 0x01
		let s = set(7, 1);

		// WHEN asking for it on another chain, the same round, or a later one
		// THEN only the later round of the same chain gets it. In its own round it would be our
		// solution, not the set it was mined from
		assert!(s.for_round("0x02", 8).is_none());
		assert!(s.for_round("0x01", 7).is_none());
		assert_eq!(
			s.for_round("0x01", 9).unwrap().as_ref(),
			&Start { winners: s.winners.iter().map(|w| w.encode()).collect(), min_approval: 5 }
		);
	}

	#[test]
	fn missing_or_broken_file_gives_no_set() {
		let dir = tempfile::tempdir().unwrap();
		assert_eq!(StartSet::read(&dir.path().join("missing.json")), None);
		std::fs::write(dir.path().join("broken.json"), b"{").unwrap();
		assert_eq!(StartSet::read(&dir.path().join("broken.json")), None);
	}

	#[test]
	fn restart_in_the_middle_of_a_round_gets_the_same_set() {
		// GIVEN the set of round 7 on disk, and round 8 mined from it
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("start.json");
		set(7, 1).write(&path).unwrap();
		let mut sets = StartSets::new(Some(path.clone()));
		let before = sets.for_round("0x01", 8);
		sets.mined(set(8, 5));

		// WHEN the miner restarts during round 8
		let after = StartSets::new(Some(path.clone())).for_round("0x01", 8);

		// THEN it gets the set it mined round 8 from, so it submits the same solution
		assert_eq!(before, after);
		assert_eq!(StartSet::read(&path), Some(set(7, 1)));
	}

	#[test]
	fn next_round_starts_from_our_winners_of_the_round_before() {
		// GIVEN round 8 mined from the set of round 7
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("start.json");
		set(7, 1).write(&path).unwrap();
		let mut sets = StartSets::new(Some(path.clone()));
		sets.for_round("0x01", 8);
		sets.mined(set(8, 5));

		// WHEN round 9 is mined, with or without the end of round 8 noticed
		let noticed = {
			let mut s = StartSets::new(Some(path.clone()));
			s.mined(set(8, 5));
			s.round_over();
			s.for_round("0x01", 9)
		};
		let unnoticed = sets.for_round("0x01", 9);

		// THEN both start from the winners of round 8, which are on disk for a later restart
		assert_eq!(noticed, set(8, 5).for_round("0x01", 9));
		assert_eq!(unnoticed, noticed);
		assert_eq!(StartSet::read(&path), Some(set(8, 5)));
	}

	#[test]
	fn round_mined_too_late_still_gives_the_next_start_set() {
		// GIVEN a miner without a start set, whose search from scratch ends after the signed phase
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("start.json");
		let mut sets = StartSets::new(Some(path.clone()));
		assert!(sets.for_round("0x01", 8).is_none());
		sets.mined(set(8, 5));

		// WHEN round 8 is over and round 9 is mined
		sets.round_over();
		let start = sets.for_round("0x01", 9);

		// THEN round 9 starts from the late winners of round 8. A miner too slow to win from
		// scratch would otherwise skip every round and never get a set
		assert_eq!(start, set(8, 5).for_round("0x01", 9));
		assert_eq!(StartSet::read(&path), Some(set(8, 5)));
	}
}
