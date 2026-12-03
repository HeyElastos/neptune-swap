//! Paying from the wallet: choose coins, unlock them, build the transaction and
//! its proof, against a `SpendBasis`: the wallet's own membership proofs
//! (kept block by block) or, for coins without one, the node's
//! (`wallet_restoreMembershipProof`).
//!
//! Asking a node for membership proofs tells it which coins are being spent,
//! so the wallet's own proofs are used whenever every planned coin has one.

use anyhow::{bail, ensure, Context, Result};
use tasm_lib::prelude::Digest;
use neptune_consensus::consensus_rule_set::ConsensusRuleSet;
use neptune_consensus::transaction::validity::proof_collection::ProofCollection;
use neptune_consensus::transaction::primitive_witness::PrimitiveWitness;
use neptune_consensus::transaction::{Transaction, TransactionProof};
use neptune_primitives::network::Network;
use neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
use neptune_mutator_set::ms_membership_proof::MsMembershipProof;
use neptune_mutator_set::mutator_set_accumulator::MutatorSetAccumulator;
use neptune_mutator_set::removal_record::absolute_index_set::AbsoluteIndexSet;
use neptune_primitives::block_height::BlockHeight;
use neptune_primitives::timestamp::Timestamp;
use neptune_rpc_api::model::wallet::mutator_set::RpcMsMembershipSnapshot;
use neptune_wallet::address::{ReceivingAddress, SpendingKey};
use neptune_wallet::transaction_details::TransactionDetails;
use neptune_wallet::transaction_output::TxOutput;
use neptune_wallet::unlocked_utxo::UnlockedUtxo;
use serde::Serialize;

use crate::{index_set_of, Coin, LightWallet, KEY_GAP, SCANNED_KEY_TYPES};

/// The coins a payment spends, and what the node must prove membership for.
pub struct SpendPlan {
    /// Positions in the wallet's coin list.
    pub coins: Vec<usize>,
    pub index_sets: Vec<AbsoluteIndexSet>,
    pub amount: NativeCurrencyAmount,
    pub fee: NativeCurrencyAmount,
}

/// What a spend is built against: the mutator set after some block, and each
/// planned coin's membership proof in it (in the plan's order).
pub struct SpendBasis {
    pub mutator_set: MutatorSetAccumulator,
    pub height: u64,
    pub proofs: Vec<MsMembershipProof>,
    /// True when the proofs are the wallet's own: no node learned the coins.
    pub own: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Built {
    pub inputs: usize,
    pub change: String,
}

pub fn parse_amount(text: &str) -> Result<NativeCurrencyAmount> {
    let amount = NativeCurrencyAmount::coins_from_str(text.trim()).context("not an NPT amount")?;
    ensure!(!amount.is_negative(), "amounts cannot be negative");
    Ok(amount)
}

/// How long a pending payment keeps its coins from other transactions (ms).
pub const PENDING_HOLD_MS: u64 = 24 * 3_600_000;

impl LightWallet {
    /// Picks unspent coins, largest first, that are spendable at `now_ms`
    /// and together cover `amount + fee`.
    pub fn plan_spend(&self, amount: &str, fee: &str, now_ms: u64) -> Result<SpendPlan> {
        self.plan_spend_avoiding(amount, fee, now_ms, &[])
    }

    /// As [`Self::plan_spend`], leaving out the coins a sent transaction not yet mined spends
    /// (the pending payments' and `avoid`): two transactions never plan the same coin.
    pub fn plan_spend_avoiding(&self, amount: &str, fee: &str, now_ms: u64, avoid: &[Digest]) -> Result<SpendPlan> {
        let (amount, fee) = (parse_amount(amount)?, parse_amount(fee)?);
        // A pending payment holds its coins for a day at most: one the node dropped never
        // keeps them for good.
        let held = |p: &crate::history::PendingSend| now_ms < p.time_ms.saturating_add(PENDING_HOLD_MS);
        let busy = |c: &Coin| avoid.contains(&c.index_set_hash) || self.state.pending.iter().any(|p| held(p) && p.coins.contains(&c.index_set_hash));
        ensure!(amount.is_positive(), "send a positive amount");
        let needed = amount + fee;
        let now = Timestamp::millis(now_ms);
        let mut candidates: Vec<(usize, &Coin)> = self
            .state
            .coins
            .iter()
            .enumerate()
            .filter(|(_, c)| c.spent_height.is_none() && c.utxo.can_spend_at(now) && !busy(c))
            .collect();
        candidates.sort_by_key(|(_, c)| std::cmp::Reverse(c.utxo.get_native_currency_amount()));
        let mut chosen = vec![];
        let mut total = NativeCurrencyAmount::coins(0);
        for (i, coin) in candidates {
            if total >= needed {
                break;
            }
            total = total + coin.utxo.get_native_currency_amount();
            chosen.push(i);
        }
        if total < needed {
            bail!("not enough spendable NPT: {} available, {} needed", crate::npt(total), crate::npt(needed));
        }
        let index_sets = chosen.iter().map(|&i| index_set_of(&self.state.coins[i])).collect();
        Ok(SpendPlan { coins: chosen, index_sets, amount, fee })
    }

    /// The unspent coins that must lustrate when spent, under the chain's `barrier` (see
    /// [`lustration_barrier`]): this wallet builds no lustration announcement, so it leaves
    /// them out of what it plans rather than build a transaction the chain refuses.
    pub fn must_lustrate(&self, barrier: Option<u64>) -> Vec<Digest> {
        let Some(barrier) = barrier else { return vec![] };
        self.state
            .coins
            .iter()
            .filter(|c| c.spent_height.is_none())
            .filter(|c| crate::index_set_of(c).aocl_range().map_or(true, |(low, _)| low <= barrier))
            .map(|c| c.index_set_hash)
            .collect()
    }

    /// Exactly the coins `coins` (index-set hashes) for `amount` plus `fee`: how a lock that
    /// may have gone out is made again, so at most one of the two can land. `None` when one
    /// of them is no longer unspent in this wallet (a transaction spending it landed).
    pub fn plan_coins(&self, coins: &[Digest], amount: &str, fee: &str) -> Result<Option<SpendPlan>> {
        let (amount, fee) = (parse_amount(amount)?, parse_amount(fee)?);
        ensure!(!coins.is_empty(), "no coins named");
        let mut chosen = vec![];
        for hash in coins {
            match self.state.coins.iter().position(|c| c.index_set_hash == *hash && c.spent_height.is_none()) {
                Some(i) => chosen.push(i),
                None => return Ok(None),
            }
        }
        let total = chosen.iter().fold(NativeCurrencyAmount::coins(0), |t, &i| t + self.state.coins[i].utxo.get_native_currency_amount());
        ensure!(total >= amount + fee, "those coins no longer cover the amount and fee");
        let index_sets = chosen.iter().map(|&i| index_set_of(&self.state.coins[i])).collect();
        Ok(Some(SpendPlan { coins: chosen, index_sets, amount, fee }))
    }

    /// Spends the one unspent coin whose index set hashes to `index_set_hash`, whole, less
    /// `fee`: how a lock that never landed is made impossible (its input spent back).
    pub fn plan_coin(&self, index_set_hash: Digest, fee: &str) -> Result<SpendPlan> {
        let fee = parse_amount(fee)?;
        let i = self
            .state
            .coins
            .iter()
            .position(|c| c.index_set_hash == index_set_hash && c.spent_height.is_none())
            .context("that coin is not unspent in this wallet")?;
        let amount = self.state.coins[i].utxo.get_native_currency_amount() + -fee;
        ensure!(amount.is_positive(), "the fee would take the whole coin");
        Ok(SpendPlan { coins: vec![i], index_sets: vec![index_set_of(&self.state.coins[i])], amount, fee })
    }

    /// The wallet's own basis for `plan`, when it keeps the mutator set and
    /// every planned coin has a proof of its own.
    pub fn own_basis(&self, plan: &SpendPlan) -> Option<SpendBasis> {
        let mutator_set = self.state.mutator_set.clone()?;
        let height = self.state.sync?.height;
        let proofs = plan
            .coins
            .iter()
            .map(|&i| self.state.coins[i].membership_proof.clone())
            .collect::<Option<Vec<_>>>()?;
        Some(SpendBasis { mutator_set, height, proofs, own: true })
    }

    /// A basis from the node's `snapshot` for `plan`'s index sets.
    pub fn node_basis(&self, plan: &SpendPlan, snapshot: RpcMsMembershipSnapshot) -> Result<SpendBasis> {
        ensure!(snapshot.membership_proofs.len() == plan.coins.len(), "the node returned the wrong number of membership proofs");
        let proofs = plan
            .coins
            .iter()
            .zip(snapshot.membership_proofs)
            .map(|(&i, proof)| {
                let coin = &self.state.coins[i];
                proof
                    .extract_ms_membership_proof(coin.aocl_index, coin.sender_randomness, coin.receiver_preimage)
                    .context("the node's membership proof does not cover the coin")
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(SpendBasis {
            mutator_set: snapshot.synced_mutator_set.into(),
            height: snapshot.synced_height.value(),
            proofs,
            own: false,
        })
    }

    fn spending_key(&self, coin: &Coin) -> Result<SpendingKey> {
        let key_type = SCANNED_KEY_TYPES
            .into_iter()
            .find(|t| *t as u8 == coin.key_type)
            .context("coin of an unknown key type")?;
        Ok(self.entropy.nth_spending_key(key_type, coin.key_index))
    }

    /// The transaction for `plan`, paying `to` (bech32m) and returning change
    /// to a fresh change key, against `basis`.
    pub fn build_payment(&mut self, to: &str, plan: &SpendPlan, basis: SpendBasis, now_ms: u64) -> Result<(TransactionDetails, Built)> {
        let recipient = ReceivingAddress::from_bech32m(to.trim(), self.state.network).context("not an address for this network")?;
        let height = BlockHeight::from(basis.height);
        let output = TxOutput::onchain_native_currency(
            plan.amount,
            self.entropy.generate_sender_randomness(height, recipient.privacy_digest()),
            recipient,
            false,
        );
        self.build_spend(plan, basis, output, now_ms)
    }

    /// Spends the plan's coins into `output` (worth `plan.amount`), with the
    /// rest, less the fee, as change to the next Symmetric key.
    pub(crate) fn build_spend(&mut self, plan: &SpendPlan, basis: SpendBasis, output: TxOutput, now_ms: u64) -> Result<(TransactionDetails, Built)> {
        let network = self.state.network;
        ensure!(basis.proofs.len() == plan.coins.len(), "wrong number of membership proofs");
        ensure!(output.native_currency_amount() == plan.amount, "the output does not carry the planned amount");
        let mutator_set = basis.mutator_set;
        let height = BlockHeight::from(basis.height);
        let source = if basis.own { "the wallet's own" } else { "the node's" };

        let mut inputs = vec![];
        let mut total = NativeCurrencyAmount::coins(0);
        for (&i, membership) in plan.coins.iter().zip(basis.proofs) {
            let coin = self.state.coins[i].clone();
            let key = self.spending_key(&coin)?;
            ensure!(
                mutator_set.verify(neptune_consensus::tasm_lib::prelude::Tip5::hash(&coin.utxo), &membership),
                "a membership proof ({source}) does not verify"
            );
            total = total + coin.utxo.get_native_currency_amount();
            inputs.push(UnlockedUtxo::unlock(coin.utxo, key.lock_script_and_witness(), membership));
        }

        let mut outputs = vec![output];
        let change = total + -(plan.amount + plan.fee);
        let mut change_text = "0".to_string();
        if change.is_positive() {
            let index = self.state.next_change;
            let change_key: SpendingKey = self.entropy.nth_symmetric_key(index).into();
            let change_address = change_key.to_address();
            outputs.push(TxOutput::onchain_native_currency_as_change(
                change,
                self.entropy.generate_sender_randomness(height, change_address.privacy_digest()),
                change_address,
            ));
            self.state.next_change += 1;
            // Keep the scanned window ahead of the change keys in use.
            let mut wanted = self.state.derived;
            wanted[1] = wanted[1].max(self.state.next_change + KEY_GAP);
            self.derive_up_to(wanted);
            change_text = crate::npt(change);
        }

        let details = TransactionDetails::new(
            inputs,
            outputs,
            plan.fee,
            None,
            Timestamp::millis(now_ms),
            mutator_set,
            network,
        );
        Ok((details, Built { inputs: plan.coins.len(), change: change_text }))
    }
}

/// Checks a primitive witness the way proving will. Each lock script runs
/// with the kernel's MAST hash as public input, as `ProofCollection` proves it
/// (`PrimitiveWitness::validate` gives lock scripts the hash of the whole
/// witness instead, which a script that reads the kernel, like the HTLC
/// refund, can never satisfy), and must be the lock its coin names. Every other
/// rule is `validate`'s, run on a copy whose lock scripts just halt.
pub async fn check_witness(witness: &PrimitiveWitness) -> Result<()> {
    use neptune_consensus::tasm_lib::triton_vm::prelude::{Program, PublicInput, VM};
    use neptune_consensus::transaction::lock_script::LockScriptAndWitness;
    use neptune_primitives::mast_hash::MastHash;

    let scripts = &witness.lock_scripts_and_witnesses;
    let coins = &witness.input_utxos.utxos;
    ensure!(scripts.len() == coins.len(), "one lock script per input");
    let kernel_hash = PublicInput::new(witness.kernel.mast_hash().reversed().values().to_vec());
    for (i, (script, coin)) in scripts.iter().zip(coins).enumerate() {
        ensure!(script.program.hash() == coin.lock_script_hash(), "input {i}: not the coin's lock script");
        VM::run(script.program.clone(), kernel_hash.clone(), script.nondeterminism())
            .map_err(|e| anyhow::anyhow!("input {i}: the lock script refuses the spend: {e}"))?;
    }
    let halt = Program::from_code("halt").expect("a program");
    let mut rest = witness.clone();
    rest.lock_scripts_and_witnesses = scripts.iter().map(|_| LockScriptAndWitness::new(halt.clone())).collect();
    rest.validate().await.map_err(|e| anyhow::anyhow!("the transaction is not valid: {e:?}"))
}

/// The shareable transaction: its kernel and a proof that reveals no secret.
/// Networks with mock proofs (regtest) get a mock proof collection; others a
/// real one. `height` is the chain's tip: it picks the consensus rule set.
pub async fn prove(details: &TransactionDetails, height: u64) -> Result<Transaction> {
    prove_witness(details.primitive_witness(), details.network, height).await
}

/// Like [`prove`], for a primitive witness already assembled. Every call to
/// `TransactionDetails::primitive_witness` rebuilds the kernel, with freshly
/// encrypted UTXO notifications, so a witness that commits to its kernel (an
/// HTLC refund proves the kernel's timestamp) is completed on one assembled
/// witness and proven from it.
pub async fn prove_witness(witness: PrimitiveWitness, network: Network, height: u64) -> Result<Transaction> {
    check_witness(&witness).await?;
    if network.use_mock_proof() {
        let proof = ProofCollection::produce_mock(&witness, true);
        return Ok(Transaction { kernel: witness.kernel, proof: TransactionProof::ProofCollection(proof) });
    }
    prove_collection(witness, network, height).await
}

/// A real `ProofCollection` (Triton VM STARKs, one per lock script, type
/// script and transaction rule) for `network` at `height`, and a self-check:
/// every proof is verified before the transaction leaves. A node's
/// `wallet_submitTransaction` checks only the kernel and lets its peers find a
/// bad proof later, so an unchecked one would wait for confirmation forever.
///
/// The prover runs out of process: the `neptune-prover` binary must sit next
/// to the running executable.
pub async fn prove_collection(witness: PrimitiveWitness, network: Network, height: u64) -> Result<Transaction> {
    use neptune_consensus::proof_abstractions::tasm::program::TritonVmProofJobOptions;
    use neptune_consensus::proof_abstractions::tasm::prover_job::ProverJobSettings;
    use neptune_consensus::proof_abstractions::triton_vm_env_vars::TritonVmEnvVars;
    use neptune_consensus::proof_abstractions::triton_vm_job_queue::{vm_job_queue, TritonVmJobPriority};
    use neptune_consensus::proof_abstractions::tx_proving_capability::TxProvingCapability;
    use neptune_consensus::transaction::transaction_proof::TransactionProofType;
    use neptune_primitives::mast_hash::MastHash;

    let rule_set = ConsensusRuleSet::infer_from(network, BlockHeight::from(height));
    let options = TritonVmProofJobOptions {
        job_priority: TritonVmJobPriority::High,
        job_settings: ProverJobSettings::new(
            None,
            network,
            TxProvingCapability::ProofCollection,
            TransactionProofType::ProofCollection,
            TritonVmEnvVars::default(),
        ),
        cancel_job_rx: None,
    };
    let proof = ProofCollection::produce(&witness, rule_set, vm_job_queue(), options)
        .await
        .map_err(|e| anyhow::anyhow!("proving failed: {e}"))?;
    let transaction = Transaction { kernel: witness.kernel, proof: TransactionProof::ProofCollection(proof) };
    ensure!(
        transaction.proof.verify(transaction.kernel.mast_hash(), network, rule_set).await,
        "the proofs do not verify; nothing was sent"
    );
    Ok(transaction)
}

/// The lustration barrier the chain enforces after `block`: an input whose possible AOCL
/// places reach down to it or below must lustrate. None before the rule's first block.
pub fn lustration_barrier(block: &neptune_rpc_api::model::wallet::block::RpcWalletBlock, network: Network) -> Option<u64> {
    let height: u64 = block.kernel.header.height.into();
    let first: u64 = neptune_consensus::consensus_rule_set::ConsensusRuleSet::first_lustration_block(network).into();
    if height < first {
        return None;
    }
    let pow: neptune_consensus::block::block_header::BlockPow = block.kernel.header.pow.clone().into();
    pow.lustration_status().ok().map(|status| status.max_lustrating_aocl_leaf_index)
}
