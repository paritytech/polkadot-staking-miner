use polkadot_sdk::{sp_npos_elections::ElectionScore, sp_runtime::Perbill};
use serde::{Deserialize, Serialize};

use crate::prelude::AccountId;

/// Submission strategy to use.
#[derive(Debug, Copy, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum SubmissionStrategy {
	/// Always submit.
	Always,
	// Submit if we are leading, or if the solution that's leading is more that the given
	// `Perbill` better than us. This helps detect obviously fake solutions and still combat
	// them.
	/// Only submit if at the time, we are the best (or equal to it).
	IfLeading,
	/// Submit if we are no worse than `Perbill` worse than the best.
	ClaimNoWorseThan(Perbill),
	/// Submit if we are leading, or if the solution that's leading is more that the given `Perbill`
	/// better than us. This helps detect obviously fake solutions and still combat them.
	ClaimBetterThan(Perbill),
}

/// Custom `impl` to parse `SubmissionStrategy` from CLI.
///
/// Possible options:
/// * --submission-strategy if-leading: only submit if leading
/// * --submission-strategy always: always submit
/// * --submission-strategy "percent-better <percent>": submit if submission is `n` percent better.
impl std::str::FromStr for SubmissionStrategy {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let s = s.trim();

		let res = if s == "if-leading" {
			Self::IfLeading
		} else if s == "always" {
			Self::Always
		} else if let Some(percent) = s.strip_prefix("no-worse-than ") {
			let percent: u32 = percent.parse().map_err(|e| format!("{e:?}"))?;
			Self::ClaimNoWorseThan(Perbill::from_percent(percent))
		} else if let Some(percent) = s.strip_prefix("percent-better ") {
			let percent: u32 = percent.parse().map_err(|e| format!("{e:?}"))?;
			Self::ClaimBetterThan(Perbill::from_percent(percent))
		} else {
			return Err(s.into());
		};
		Ok(res)
	}
}

/// Election algorithm to use for mining solutions.
#[derive(
	Debug, Copy, Clone, PartialEq, serde::Serialize, serde::Deserialize, clap::ValueEnum, Default,
)]
pub enum ElectionAlgorithm {
	/// Sequential Phragmen algorithm.
	#[default]
	#[clap(name = "seq-phragmen")]
	SeqPhragmen,
	/// PhragMMS algorithm.
	#[clap(name = "phragmms")]
	Phragmms,
	/// Max flow search with winner swaps, see `solver`.
	#[clap(name = "max-flow-swap")]
	MaxFlowSwap,
}

/// TODO: make `solver algorithm` configurable https://github.com/paritytech/polkadot-staking-miner/issues/989
#[derive(Debug, Clone, clap::Parser)]
#[cfg_attr(test, derive(PartialEq))]
pub struct MultiBlockMonitorConfig {
	#[clap(long, short, env = "SEED")]
	pub seed_or_path: String,

	#[clap(long, value_parser, default_value = "if-leading")]
	pub submission_strategy: SubmissionStrategy,

	/// Reduce the solution to prevent further trimming.
	#[clap(long, default_value_t = false)]
	pub do_reduce: bool,

	/// Chunk size for submitting solution pages. If not specified or equal to zero,
	/// all pages will be submitted concurrently. Otherwise, pages will be submitted in chunks
	/// of the specified size, waiting for each chunk to be included in a block before
	/// submitting the next chunk.
	#[clap(long, default_value_t = 0)]
	pub chunk_size: usize,

	/// Minimum number of blocks required in the signed phase before submitting a solution.
	/// If the signed phase has fewer blocks remaining, the miner will skip mining to avoid
	/// incomplete submissions and will bail any existing incomplete submissions.
	#[clap(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
	pub min_signed_phase_blocks: u32,

	/// Simulate malicious behavior by submitting max score with no solution pages.
	/// This creates invalid submissions to test the system's response to spam attacks.
	#[clap(long, default_value_t = false, hide = true)]
	pub shady: bool,

	/// Number of balancing iterations for the sequential phragmen algorithm.
	/// Higher values may produce better balanced solutions at the cost of more computation time.
	#[clap(long, default_value_t = 10)]
	pub balancing_iterations: usize,

	/// Election algorithm to use.
	#[clap(long, value_enum, default_value_t = ElectionAlgorithm::SeqPhragmen)]
	pub algorithm: ElectionAlgorithm,

	/// Most evaluations of the `max-flow-swap` search from a start set. The search ends earlier
	/// once a pass improves nothing. Without a start set it uses `COLD_WORK_BUDGET`. The result
	/// depends on it, not on threads, unless a deadline cuts the search.
	#[clap(long, default_value_t = DEFAULT_SOLVER_WORK_BUDGET)]
	pub solver_work_budget: u32,

	/// Threads for the `max-flow-swap` search, 0 = all cores. Changes the speed only.
	#[clap(long, default_value_t = 0)]
	pub solver_threads: u32,

	/// Start set file of the `max-flow-swap` search. Read at start. Each round starts from the set
	/// in it if it is from this chain and an earlier round, else from scratch with
	/// `COLD_WORK_BUDGET`. Our winners of each round mined are written to it once the round is
	/// over.
	#[clap(long)]
	pub start_set: Option<std::path::PathBuf>,

	/// Blocks left in the signed phase, seen at the last finalized block, at which the
	/// `max-flow-swap` search stops and keeps the best set reached so far. Must be more than
	/// `--min-signed-phase-blocks`. The difference covers the finality lag, registering the score
	/// and sending the pages. Defaults to 50 on Kusama Asset Hub and 64 elsewhere.
	#[clap(long)]
	pub search_stop_blocks: Option<u32>,
}

/// Default work budget of the `max-flow-swap` search, in evaluations.
pub const DEFAULT_SOLVER_WORK_BUDGET: u32 = 20_000;

/// Default of `--search-stop-blocks` where no chain default is set, the safe one.
pub const DEFAULT_SEARCH_STOP_BLOCKS: u32 = 64;

/// Path or raw data for election overrides
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum OverridesConfig {
	/// Path to a JSON file containing overrides
	Path(String),
	/// Raw overrides data
	Data(ElectionOverrides),
}

impl std::str::FromStr for OverridesConfig {
	type Err = std::convert::Infallible;
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(OverridesConfig::Path(s.to_string()))
	}
}

/// CLI configuration for election prediction
#[derive(Debug, Clone, clap::Parser, Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct PredictConfig {
	/// Desired number of validators for the prediction
	/// [If omitted, the value is fetched from the chain]
	#[clap(long)]
	pub desired_validators: Option<u32>,

	/// Output directory for prediction results
	#[clap(long, default_value = "results")]
	#[serde(skip)]
	pub output_dir: Option<String>,

	/// Number of balancing iterations for the sequential phragmen algorithm.
	/// Higher values may produce better balanced solutions at the cost of more computation time.
	#[clap(long, default_value_t = 10)]
	#[serde(default = "default_balancing_iterations")]
	pub balancing_iterations: usize,

	/// Reduce the solution to prevent further trimming.
	/// [default: false]
	#[clap(long, default_value_t = false)]
	#[serde(default)]
	pub do_reduce: bool,

	/// Block number at which to run the prediction.
	/// [If omitted, uses the latest block]
	#[clap(long)]
	#[serde(default)]
	pub block_number: Option<u32>,

	/// Path to election overrides JSON file (CLI) or raw JSON overrides (API)
	#[clap(long)]
	#[serde(default)]
	pub overrides: Option<OverridesConfig>,

	/// Election algorithm to use.
	#[clap(long, value_enum, default_value_t = ElectionAlgorithm::SeqPhragmen)]
	#[serde(default)]
	pub algorithm: ElectionAlgorithm,

	/// Most evaluations of the `max-flow-swap` search from a start set. The search ends earlier
	/// once a pass improves nothing. Without a start set it uses `COLD_WORK_BUDGET`. The result
	/// depends on it, not on threads, unless a deadline cuts the search.
	#[clap(long, default_value_t = DEFAULT_SOLVER_WORK_BUDGET)]
	#[serde(default = "default_solver_work_budget")]
	pub solver_work_budget: u32,

	/// Threads for the `max-flow-swap` search, 0 = all cores. Changes the speed only.
	#[clap(long, default_value_t = 0)]
	#[serde(default)]
	pub solver_threads: u32,

	/// Start the `max-flow-swap` search from the winners in this file, if it is from this chain
	/// and an earlier round. Written by `--save-start-set` or by `monitor`.
	#[clap(long)]
	#[serde(skip)]
	pub start_set: Option<std::path::PathBuf>,

	/// Save the winners to this file as a start set for later rounds, for `--start-set`. Made
	/// before the snapshot of a round exists, the set is usable in that round.
	#[clap(long)]
	#[serde(skip)]
	pub save_start_set: Option<std::path::PathBuf>,

	/// Stop the `max-flow-swap` search this many seconds after mining starts and keep the best
	/// set reached, as the monitor's deadline does. For testing. The result then depends on time.
	#[clap(long)]
	#[serde(skip)]
	pub search_deadline_secs: Option<u64>,
}

fn default_balancing_iterations() -> usize {
	10
}

fn default_solver_work_budget() -> u32 {
	DEFAULT_SOLVER_WORK_BUDGET
}

/// CLI configuration for the server command
#[derive(Debug, Clone, clap::Parser)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ServerConfig {
	/// The port to listen on for REST API requests.
	#[clap(long, short, env = "PORT", default_value_t = 8080)]
	pub port: u16,

	/// The address to listen on for REST API requests.
	#[clap(long, short, default_value = "127.0.0.1")]
	pub listen: String,
}

/// Validator prediction output
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatorsPrediction {
	pub metadata: PredictionMetadata,
	pub results: Vec<ValidatorInfo>,
}

/// Prediction metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictionMetadata {
	pub timestamp: String,
	pub desired_validators: u32,
	pub round: u32,
	pub block_number: u32,
	pub solution_score: Option<ElectionScore>,
	pub data_source: String,
}

/// Validator information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatorInfo {
	pub account: String,
	pub total_stake: String, // Token amount as string
	pub self_stake: String,  // Token amount as string
	pub nominator_count: usize,
	pub nominators: Vec<NominatorAllocation>,
}

/// Nominator allocation details for a validator
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NominatorAllocation {
	pub address: String,
	pub allocated_stake: String, // Token amount as string
}

/// Nominator prediction output
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NominatorsPrediction {
	pub nominators: Vec<NominatorPrediction>,
}

/// Nominator prediction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NominatorPrediction {
	pub address: String,
	pub stake: String, // Token amount as string
	pub active_validators: Vec<ValidatorStakeAllocation>,
	pub inactive_validators: Vec<String>,
	pub waiting_validators: Vec<String>,
}

/// Validator stake allocation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatorStakeAllocation {
	pub validator: String,
	pub allocated_stake: String, // Token amount as string
}

pub(crate) type NominatorData = (AccountId, u64, Vec<AccountId>);
pub(crate) type ValidatorData = (AccountId, u128);

// ============================================================================
// Custom Data File Format Types
// ============================================================================

/// Candidate to add to the election, optionally with an arbitrary self-stake.
///
/// Accepts either a bare address (`"addr"`, self-stake 0) or an `["addr", self_stake]` pair. A
/// candidate's self-stake is what makes it electable, so injecting candidates that are not bonded
/// on-chain requires the pair form.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum CandidateInclude {
	Address(String),
	WithSelfStake(String, u64),
}

impl CandidateInclude {
	/// Address and self-stake of the candidate; a bare address has no self-stake.
	pub fn parts(&self) -> (&str, u64) {
		match self {
			Self::Address(address) => (address, 0),
			Self::WithSelfStake(address, self_stake) => (address, *self_stake),
		}
	}
}

/// JSON format for election overrides
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ElectionOverrides {
	#[serde(default)]
	pub candidates_include: Vec<CandidateInclude>,
	#[serde(default)]
	pub candidates_exclude: Vec<String>,
	#[serde(default)]
	pub voters_include: Vec<(String, u64, Vec<String>)>,
	#[serde(default)]
	pub voters_exclude: Vec<String>,
}

/// Data source for election data
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ElectionDataSource {
	Snapshot,
	Staking,
}

// ============================================================================
// Simulate Endpoint Types
// ============================================================================

/// Run parameters used for the simulation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulateRunParameters {
	pub block_number: u32,
	pub desired_validators: u32,
	pub balancing_iterations: usize,
	pub do_reduce: bool,
	pub algorithm: ElectionAlgorithm,
	pub solver_work_budget: u32,
	pub solver_threads: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub overrides: Option<OverridesConfig>,
}

/// Response for the /simulate endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulateResult {
	pub run_parameters: SimulateRunParameters,
	pub validators: ValidatorsPrediction,
	pub nominators: NominatorsPrediction,
}

// ============================================================================
// Snapshot Endpoint Types
// ============================================================================

/// Snapshot configuration metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotConfig {
	pub block_number: u32,
	pub round: u32,
	pub data_source: ElectionDataSource,
}

/// Nominator in snapshot (raw data)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotNominator {
	pub account: String,
	pub stake: String, // Value in planck
	pub targets: Vec<String>,
}

/// Snapshot response data
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotResult {
	pub validators: Vec<String>,
	pub nominators: Vec<SnapshotNominator>,
	pub config: SnapshotConfig,
}
