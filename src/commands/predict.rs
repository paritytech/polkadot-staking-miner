//! Predict command implementation for election prediction
use polkadot_sdk::pallet_election_provider_multi_block::unsigned::miner::MinerConfig;

use crate::{
	client::Client,
	commands::types::{
		ElectionDataSource, NominatorsPrediction, PredictConfig, ValidatorsPrediction,
	},
	dynamic::{
		election_data::{PredictionContext, build_predictions_from_solution, fetch_snapshots},
		multi_block::{mine_solution, solution_winners},
		update_metadata_constants,
	},
	error::Error,
	prelude::{AccountId, LOG_TARGET},
	runtime::multi_block::{self as runtime},
	start_set::StartSet,
	static_types::multi_block::Pages,
	utils::{TimedFuture, get_block_hash, get_chain_properties, write_data_to_json_file},
};

/// Run the election prediction with the given configuration
pub async fn predict_cmd<T>(client: Client, config: PredictConfig) -> Result<(), Error>
where
	T: MinerConfig<AccountId = AccountId> + Send + Sync + 'static,
	T::Solution: Send,
	T::Pages: Send,
	T::TargetSnapshotPerBlock: Send,
	T::VoterSnapshotPerBlock: Send,
	T::MaxVotesPerVoter: Send,
{
	let output_dir_str = config.output_dir.clone().unwrap_or_else(|| "results".to_string());
	let (validators_prediction, nominators_prediction) =
		run_prediction::<T>(client, config).await?;

	// Determine output file paths
	// Create output directory if it doesn't exist
	let output_dir = std::path::Path::new(&output_dir_str);
	std::fs::create_dir_all(output_dir).map_err(|e| {
		Error::Other(format!("Failed to create output directory {}: {}", output_dir.display(), e))
	})?;

	let validators_output = output_dir.join("validators_prediction.json");
	let nominators_output = output_dir.join("nominators_prediction.json");
	// Save validators prediction
	write_data_to_json_file(&validators_prediction, &validators_output).await?;

	log::info!(
		target: LOG_TARGET,
		"Validators prediction saved to {}",
		validators_output.display()
	);

	// Save nominators prediction
	write_data_to_json_file(&nominators_prediction, &nominators_output).await?;

	log::info!(
		target: LOG_TARGET,
		"Nominators prediction saved to {}",
		nominators_output.display()
	);

	Ok(())
}

/// Core prediction logic reusable by CLI and Server
pub async fn run_prediction<T>(
	client: Client,
	config: PredictConfig,
) -> Result<(ValidatorsPrediction, NominatorsPrediction), Error>
where
	T: MinerConfig<AccountId = AccountId> + Send + Sync + 'static,
	T::Solution: Send,
	T::Pages: Send,
	T::TargetSnapshotPerBlock: Send,
	T::VoterSnapshotPerBlock: Send,
	T::MaxVotesPerVoter: Send,
{
	// Update metadata constants
	update_metadata_constants(
		&client.chain_api().await.at_current_block().await.map_err(subxt::Error::from)?,
	)?;
	crate::dynamic::set_balancing_iterations(config.balancing_iterations);
	crate::dynamic::set_algorithm(config.algorithm);
	crate::dynamic::set_solver_params(config.solver_work_budget, config.solver_threads);

	let n_pages = Pages::get();

	// Determine block number: use provided or latest
	let block_number = if let Some(block_num) = config.block_number {
		block_num
	} else {
		client
			.chain_api()
			.await
			.at_current_block()
			.await
			.map_err(|e| Error::Other(format!("Failed to fetch latest block number: {e}")))?
			.block_number() as u32
	};

	log::info!(target: LOG_TARGET, "Using block number: {block_number}");

	// Get AtBlock at the specified block number
	let at_block = if let Some(block_num) = config.block_number {
		// Get block hash from block number
		let block_hash = get_block_hash(&client, block_num).await?;

		crate::utils::storage_at(Some(block_hash), &*client.chain_api().await).await?
	} else {
		client.chain_api().await.at_current_block().await.map_err(subxt::Error::from)?
	};

	let current_round = at_block
		.storage()
		.fetch(runtime::storage().multi_block_election().round(), ())
		.await
		.map_err(subxt::Error::from)?
		.decode()
		.map_err(subxt::Error::from)?;

	let desired_targets = match config.desired_validators {
		Some(targets) => targets,
		None => {
			// Fetch from chain
			at_block
				.storage()
				.try_fetch(runtime::storage().staking().validator_count(), ())
				.await
				.map_err(|e| {
					Error::Other(format!("Failed to fetch Desired Targets from chain: {e}"))
				})?
				.ok_or_else(|| {
					Error::Other("Desired validators not found in chain storage".to_string())
				})?
				.decode()
				.map_err(|e| Error::Other(format!("Failed to decode Desired Targets: {e}")))?
		},
	};

	let genesis_hash = format!("{:?}", client.chain_api().await.genesis_hash());
	let start = config
		.start_set
		.as_deref()
		.and_then(StartSet::read)
		.and_then(|set| set.for_round(&genesis_hash, current_round));

	let (target_snapshot, voter_snapshot, data_source) =
		fetch_snapshots::<T>(n_pages, current_round, &at_block, config.overrides).await?;

	log::debug!(
		target: LOG_TARGET,
		"Mining solution with desired_targets={}, candidates={}, voter pages={}",
		desired_targets,
		target_snapshot.len(),
		voter_snapshot.len()
	);

	// Use actual voter page count, not the chain's max pages
	// Staking/Overridden data may have added some pages
	let n_pages = n_pages.max(voter_snapshot.len() as u32);

	// Mine the solution with timeout to prevent indefinite hanging
	const MINING_TIMEOUT_SECS: u64 = 600; // 10 minutes
	log::debug!(target: LOG_TARGET, "Mining solution for block #{block_number} round {current_round}");

	let deadline = config.search_deadline_secs.map(|secs| {
		let deadline = crate::solver::Deadline::default();
		let reached = deadline.reached.clone();
		tokio::spawn(async move {
			tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
			reached.store(true, std::sync::atomic::Ordering::Relaxed);
		});
		deadline
	});

	let paged_raw_solution = match tokio::time::timeout(
		std::time::Duration::from_secs(MINING_TIMEOUT_SECS),
		mine_solution::<T>(
			target_snapshot.clone(),
			voter_snapshot.clone(),
			n_pages,
			current_round,
			desired_targets,
			block_number,
			config.do_reduce,
			crate::solver::Context { cancel: None, start, deadline },
		)
		.timed(),
	)
	.await
	{
		Ok((Ok(sol), dur)) => {
			log::info!(target: LOG_TARGET, "Mining solution took {}ms for block #{}", dur.as_millis(), block_number);
			sol
		},
		Ok((Err(e), dur)) => {
			log::error!(target: LOG_TARGET, "Mining failed after {}ms: {:?}", dur.as_millis(), e);
			return Err(e);
		},
		Err(_) => {
			log::error!(target: LOG_TARGET, "Mining solution timed out after {MINING_TIMEOUT_SECS} seconds for block #{block_number}");
			return Err(Error::Timeout(crate::error::TimeoutError::Mining {
				timeout_secs: MINING_TIMEOUT_SECS,
			}));
		},
	};

	if let Some(path) = &config.save_start_set {
		// Without the snapshot of this round, the set comes from staking state before the
		// election. It is not a solution we mined for this round, so the monitor may use it now.
		let round = match data_source {
			ElectionDataSource::Snapshot => current_round,
			ElectionDataSource::Staking => current_round.saturating_sub(1),
		};
		let set = StartSet {
			genesis_hash,
			round,
			minimal_stake: paged_raw_solution.score.minimal_stake,
			winners: solution_winners::<T>(&paged_raw_solution, &target_snapshot),
		};
		set.write(path)?;
		log::info!(target: LOG_TARGET, "Start set saved to {}", path.display());
	}

	let (ss58_prefix, token_decimals, token_symbol) = get_chain_properties(client.clone()).await?;

	let prediction_ctx = PredictionContext {
		round: current_round,
		desired_targets,
		block_number,
		ss58_prefix,
		token_decimals,
		token_symbol: &token_symbol,
		data_source: data_source.clone(),
	};

	let (validators_prediction, nominators_prediction) = build_predictions_from_solution::<T>(
		&paged_raw_solution,
		&target_snapshot,
		&voter_snapshot,
		&prediction_ctx,
	)?;

	Ok((validators_prediction, nominators_prediction))
}
