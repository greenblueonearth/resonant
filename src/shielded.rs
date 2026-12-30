use crate::wallet::Wallet;
use orchard::builder::{Builder, BundleType, InProgress, Unauthorized};
use orchard::bundle::{BatchValidator, BundleVersion};
use orchard::circuit::{OrchardCircuitVersion, ProvingKey, VerifyingKey};
use orchard::keys::{FullViewingKey, Scope, SpendAuthorizingKey, SpendingKey};
use orchard::note::{ExtractedNoteCommitment, Note};
use orchard::Proof as OrchardProof;
use orchard::tree::{Anchor, MerkleHashOrchard, MerklePath};
use orchard::value::NoteValue;
use rand::rand_core::UnwrapErr;
use rand::rngs::SysRng;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Cursor;
use std::sync::OnceLock;
use transparent::address::Script;
use transparent::bundle::{self as transparent_bundle, EffectsOnly};
use transparent::sighash::TransparentAuthorizingContext;
use incrementalmerkletree::{frontier::Frontier, Hashable, Level};
use zcash_primitives::transaction::Authorization;
use zcash_primitives::transaction::sighash::{PrecomputedSighashData, SignableInput};
use zcash_primitives::transaction::{Authorized, Transaction, TransactionData, TxVersion};
use zcash_protocol::consensus::{BlockHeight, BranchId};
use zcash_protocol::value::{ZatBalance, Zatoshis};
use zip32::AccountId;

const MAX_SHIELDED_TRANSACTION_SIZE: usize = 1_000_000;
const ORCHARD_BRANCH_ID: BranchId = BranchId::Nu6_2;
pub const ORCHARD_CHAIN_LOCK_TIME: u32 = u32::from_le_bytes(*b"RSO1");

pub fn shielded_transaction_hash(transaction: &[u8]) -> String {
    let mut payload = b"resonant/orchard-transaction/v1".to_vec();
    payload.extend_from_slice(transaction);
    blake3::hash(&payload).to_hex().to_string()
}

static ORCHARD_VERIFYING_KEY: OnceLock<VerifyingKey> = OnceLock::new();
static ORCHARD_PROVING_KEY: OnceLock<ProvingKey> = OnceLock::new();

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrchardWallet {
    seed: String,
    address: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShieldedDeposit {
    transaction: Vec<u8>,
    sender: String,
    public_key: String,
    amount: u64,
    signature: String,
}

impl ShieldedDeposit {
    pub fn sign(wallet: &Wallet, amount: u64, transaction: Vec<u8>) -> Result<Self, String> {
        if amount == 0 || amount > i64::MAX as u64 {
            return Err("shielded deposit amount is outside the supported range".to_string());
        }
        if Wallet::address_for_public_key(&wallet.public_key)? != wallet.address {
            return Err("deposit wallet address does not match public key".to_string());
        }
        let mut deposit = Self {
            transaction,
            sender: wallet.address.clone(),
            public_key: wallet.public_key.clone(),
            amount,
            signature: String::new(),
        };
        deposit.signature = wallet.sign(&deposit.signing_message())?;
        Ok(deposit)
    }

    pub fn verify(&self) -> Result<(), String> {
        if self.amount == 0 || self.amount > i64::MAX as u64 {
            return Err("shielded deposit amount is outside the supported range".to_string());
        }
        if Wallet::address_for_public_key(&self.public_key)? != self.sender
            || !Wallet::verify(&self.public_key, &self.signing_message(), &self.signature)
        {
            return Err("invalid shielded deposit authorization".to_string());
        }
        Ok(())
    }

    pub fn sender(&self) -> &str {
        &self.sender
    }

    pub fn amount(&self) -> u64 {
        self.amount
    }

    pub fn transaction(&self) -> &[u8] {
        &self.transaction
    }

    pub fn id(&self) -> String {
        shielded_transaction_hash(&self.transaction)
    }

    pub fn commitment_hash(&self) -> String {
        let payload = serde_json::to_vec(self)
            .expect("Orchard deposit serialization is infallible");
        let mut bytes = b"resonant/orchard-deposit-commitment/v1".to_vec();
        bytes.extend_from_slice(&payload);
        blake3::hash(&bytes).to_hex().to_string()
    }

    fn signing_message(&self) -> Vec<u8> {
        serde_json::to_vec(&(
            "resonant/orchard-deposit/v1",
            &self.sender,
            self.amount,
            shielded_transaction_hash(&self.transaction),
        ))
        .expect("Orchard deposit signing message serialization is infallible")
    }
}

impl OrchardWallet {
    pub fn new() -> Self {
        let seed: [u8; 32] = rand::random();
        let spending_key = SpendingKey::from_zip32_seed(&seed, 133, AccountId::ZERO)
            .expect("a 32-byte random seed supports ZIP-32 derivation");
        let viewing_key = FullViewingKey::from(&spending_key);
        let address = viewing_key
            .address_at(0u32, Scope::External)
            .to_raw_address_bytes();
        Self {
            seed: hex::encode(seed),
            address: hex::encode(address),
        }
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn validate(&self) -> Result<(), String> {
        let spending_key = self.spending_key()?;
        let viewing_key = FullViewingKey::from(&spending_key);
        let expected = hex::encode(
            viewing_key
                .address_at(0u32, Scope::External)
                .to_raw_address_bytes(),
        );
        if self.address != expected {
            return Err("Orchard wallet address does not match spending key".to_string());
        }
        Ok(())
    }

    fn spending_key(&self) -> Result<SpendingKey, String> {
        let seed: [u8; 32] = hex::decode(&self.seed)
            .map_err(|error| format!("invalid Orchard wallet key: {error}"))?
            .try_into()
            .map_err(|_| "Orchard wallet seed must be 32 bytes".to_string())?;
        SpendingKey::from_zip32_seed(&seed, 133, AccountId::ZERO)
            .map_err(|error| format!("invalid Orchard wallet seed: {error}"))
    }
}

impl Default for OrchardWallet {
    fn default() -> Self {
        Self::new()
    }
}

struct SpendableOrchardNote {
    note: Note,
    merkle_path: MerklePath,
}

struct OrchardBuildAuthorization;

impl Authorization for OrchardBuildAuthorization {
    type TransparentAuth = NoTransparentInputs;
    type SaplingAuth = <Authorized as Authorization>::SaplingAuth;
    type OrchardAuth = InProgress<OrchardProof, Unauthorized>;
}

#[derive(Debug)]
struct NoTransparentInputs;

impl transparent_bundle::Authorization for NoTransparentInputs {
    type ScriptSig = ();
}

impl TransparentAuthorizingContext for NoTransparentInputs {
    fn input_amounts(&self) -> Vec<Zatoshis> {
        Vec::new()
    }

    fn input_scriptpubkeys(&self) -> Vec<Script> {
        Vec::new()
    }
}

struct ShieldedSighashAuthorization;

impl Authorization for ShieldedSighashAuthorization {
    type TransparentAuth = EffectsOnly;
    type SaplingAuth = <Authorized as Authorization>::SaplingAuth;
    type OrchardAuth = <Authorized as Authorization>::OrchardAuth;
}

struct NoTransparentBundle;

impl transparent_bundle::MapAuth<transparent_bundle::Authorized, EffectsOnly>
    for NoTransparentBundle
{
    fn map_script_sig(&self, _: Script) {}

    fn map_authorization(
        &self,
        _: transparent_bundle::Authorized,
    ) -> transparent_bundle::EffectsOnly {
        unreachable!("transparent bundles are rejected before sighash conversion")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedOrchardTransaction {
    anchor: [u8; 32],
    value_balance: i64,
    nullifiers: Vec<[u8; 32]>,
    note_commitments: Vec<[u8; 32]>,
}

impl VerifiedOrchardTransaction {
    pub fn value_balance(&self) -> i64 {
        self.value_balance
    }

    pub fn nullifier_count(&self) -> usize {
        self.nullifiers.len()
    }

    pub fn note_commitment_count(&self) -> usize {
        self.note_commitments.len()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct AnchorRecord {
    commitment_count: usize,
    root: [u8; 32],
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrchardPoolState {
    commitments: Vec<[u8; 32]>,
    nullifiers: BTreeSet<[u8; 32]>,
    anchors: Vec<AnchorRecord>,
}

impl OrchardPoolState {
    pub fn new() -> Self {
        Self {
            commitments: Vec::new(),
            nullifiers: BTreeSet::new(),
            anchors: vec![AnchorRecord {
                commitment_count: 0,
                root: Anchor::empty_tree().to_bytes(),
            }],
        }
    }

    pub fn root(&self) -> Result<[u8; 32], String> {
        Ok(frontier_from_commitments(&self.commitments)?.root().to_bytes())
    }

    pub fn nullifier_count(&self) -> usize {
        self.nullifiers.len()
    }

    fn spendable_notes(
        &self,
        wallet: &OrchardWallet,
        transactions: &[&[u8]],
    ) -> Result<Vec<SpendableOrchardNote>, String> {
        wallet.validate()?;
        let spending_key = wallet.spending_key()?;
        let viewing_key = FullViewingKey::from(&spending_key);
        let incoming_viewing_key = viewing_key.to_ivk(Scope::External);
        let mut commitment_offset = 0usize;
        let mut spendable = Vec::new();

        for bytes in transactions {
            let bundle = verified_orchard_bundle(bytes)?;
            for (action_index, _, note, _, _) in
                bundle.decrypt_outputs_with_keys(&[incoming_viewing_key.clone()])
            {
                if note.value().inner() == 0 {
                    continue;
                }
                let nullifier = note.nullifier(&viewing_key).to_bytes();
                if self.nullifiers.contains(&nullifier) {
                    continue;
                }
                let position = commitment_offset
                    .checked_add(action_index)
                    .ok_or_else(|| "Orchard note position overflows".to_string())?;
                let path = merkle_path_for_commitments(&self.commitments, position)?;
                let action = bundle
                    .actions()
                    .iter()
                    .nth(action_index)
                    .ok_or_else(|| "decrypted Orchard action is missing".to_string())?;
                if path.root(*action.cmx()).to_bytes() != self.root()? {
                    return Err("Orchard note witness does not match the current root".to_string());
                }
                spendable.push(SpendableOrchardNote {
                    note,
                    merkle_path: path,
                });
            }
            commitment_offset = commitment_offset
                .checked_add(bundle.actions().len())
                .ok_or_else(|| "Orchard commitment count overflows".to_string())?;
        }

        if commitment_offset != self.commitments.len() {
            return Err("Orchard transaction history does not match pool state".to_string());
        }
        Ok(spendable)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.anchors.first()
            != Some(&AnchorRecord {
                commitment_count: 0,
                root: Anchor::empty_tree().to_bytes(),
            })
        {
            return Err("invalid Orchard genesis anchor".to_string());
        }

        let mut frontier = Frontier::<MerkleHashOrchard, 32>::empty();
        let mut previous_count = 0;
        for anchor in self.anchors.iter().skip(1) {
            if anchor.commitment_count <= previous_count
                || anchor.commitment_count > self.commitments.len()
            {
                return Err("invalid Orchard anchor history".to_string());
            }
            append_commitments(
                &mut frontier,
                &self.commitments[previous_count..anchor.commitment_count],
            )?;
            if frontier.root().to_bytes() != anchor.root {
                return Err("Orchard anchor does not match commitment history".to_string());
            }
            previous_count = anchor.commitment_count;
        }
        if previous_count != self.commitments.len() {
            return Err("Orchard commitment history is incomplete".to_string());
        }
        if self.nullifiers.len() > self.commitments.len() {
            return Err("Orchard nullifier count exceeds commitment count".to_string());
        }
        Ok(())
    }

    pub fn apply_transaction(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.apply_verified(verify_orchard_transaction(bytes)?, 0)
    }

    pub fn apply_deposit(&mut self, deposit: &ShieldedDeposit) -> Result<(), String> {
        deposit.verify()?;
        let amount = i64::try_from(deposit.amount)
            .map_err(|_| "shielded deposit amount is outside the supported range".to_string())?;
        self.apply_verified(
            verify_orchard_transaction(&deposit.transaction)?,
            -amount,
        )
    }

    fn apply_verified(
        &mut self,
        verified: VerifiedOrchardTransaction,
        expected_value_balance: i64,
    ) -> Result<(), String> {
        if verified.value_balance != expected_value_balance {
            return Err("Orchard value balance does not match the operation".to_string());
        }
        if !self.anchors.iter().any(|anchor| anchor.root == verified.anchor) {
            return Err("Orchard transaction references an unknown anchor".to_string());
        }
        let mut candidate = self.clone();
        for nullifier in verified.nullifiers {
            if !candidate.nullifiers.insert(nullifier) {
                return Err("Orchard nullifier has already been spent".to_string());
            }
        }
        candidate.commitments.extend(verified.note_commitments);
        let root = candidate.root()?;
        candidate.anchors.push(AnchorRecord {
            commitment_count: candidate.commitments.len(),
            root,
        });
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }
}

impl Default for OrchardPoolState {
    fn default() -> Self {
        Self::new()
    }
}

fn frontier_from_commitments(
    commitments: &[[u8; 32]],
) -> Result<Frontier<MerkleHashOrchard, 32>, String> {
    let mut frontier = Frontier::empty();
    append_commitments(&mut frontier, commitments)?;
    Ok(frontier)
}

fn append_commitments(
    frontier: &mut Frontier<MerkleHashOrchard, 32>,
    commitments: &[[u8; 32]],
) -> Result<(), String> {
    for bytes in commitments {
        let commitment = Option::<ExtractedNoteCommitment>::from(
            ExtractedNoteCommitment::from_bytes(bytes),
        )
        .ok_or_else(|| "invalid Orchard note commitment encoding".to_string())?;
        if !frontier.append(MerkleHashOrchard::from_cmx(&commitment)) {
            return Err("Orchard commitment tree is full".to_string());
        }
    }
    Ok(())
}

fn merkle_path_for_commitments(
    commitments: &[[u8; 32]],
    position: usize,
) -> Result<MerklePath, String> {
    if position >= commitments.len() {
        return Err("Orchard note position is outside the commitment tree".to_string());
    }
    let position = u32::try_from(position)
        .map_err(|_| "Orchard note position exceeds tree capacity".to_string())?;
    let mut layer = Vec::with_capacity(commitments.len());
    for bytes in commitments {
        let commitment = Option::<ExtractedNoteCommitment>::from(
            ExtractedNoteCommitment::from_bytes(bytes),
        )
        .ok_or_else(|| "invalid Orchard note commitment encoding".to_string())?;
        layer.push(MerkleHashOrchard::from_cmx(&commitment));
    }

    let mut path = Vec::with_capacity(32);
    let mut index = usize::try_from(position).unwrap();
    for level in 0..32u8 {
        let level = Level::from(level);
        let empty = MerkleHashOrchard::empty_root(level);
        path.push(layer.get(index ^ 1).cloned().unwrap_or(empty));
        let mut parents = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            let right = pair.get(1).unwrap_or(&empty);
            parents.push(MerkleHashOrchard::combine(level, &pair[0], right));
        }
        layer = parents;
        index /= 2;
    }
    let path: [MerkleHashOrchard; 32] = path
        .try_into()
        .map_err(|_| "invalid Orchard Merkle path depth".to_string())?;
    Ok(MerklePath::from_parts(position, path))
}

pub fn create_shielded_deposit_transaction(
    recipient_address: &str,
    amount: u64,
) -> Result<Vec<u8>, String> {
    if amount == 0 || amount > i64::MAX as u64 {
        return Err("shielded deposit amount is outside the supported range".to_string());
    }
    let address_bytes: [u8; 43] = hex::decode(recipient_address)
        .map_err(|error| format!("invalid Orchard address: {error}"))?
        .try_into()
        .map_err(|_| "Orchard address must be 43 bytes".to_string())?;
    let recipient = Option::from(orchard::Address::from_raw_address_bytes(&address_bytes))
        .ok_or_else(|| "invalid Orchard address encoding".to_string())?;

    let bundle_version = BundleVersion::orchard_v2();
    let mut builder = Builder::new(
        BundleType::DEFAULT,
        bundle_version,
        bundle_version.default_flags(),
        Anchor::empty_tree(),
    )
    .map_err(|error| format!("could not create Orchard bundle builder: {error}"))?;
    builder
        .add_output(None, recipient, NoteValue::from_raw(amount), [0; 512])
        .map_err(|error| format!("could not add Orchard output: {error}"))?;

    let bundle = prove_builder(builder, bundle_version)?;
    finish_orchard_bundle(bundle, &[])
}

pub fn create_shielded_transfer_transaction(
    wallet: &OrchardWallet,
    pool: &OrchardPoolState,
    chain_transactions: &[&[u8]],
    recipient_address: &str,
    amount: u64,
) -> Result<Vec<u8>, String> {
    if amount == 0 || amount > i64::MAX as u64 {
        return Err("shielded transfer amount is outside the supported range".to_string());
    }
    let recipient_bytes: [u8; 43] = hex::decode(recipient_address)
        .map_err(|error| format!("invalid Orchard recipient address: {error}"))?
        .try_into()
        .map_err(|_| "Orchard recipient address must be 43 bytes".to_string())?;
    let recipient = Option::from(orchard::Address::from_raw_address_bytes(&recipient_bytes))
        .ok_or_else(|| "invalid Orchard recipient address encoding".to_string())?;

    let spending_key = wallet.spending_key()?;
    let viewing_key = FullViewingKey::from(&spending_key);
    let spendable = pool
        .spendable_notes(wallet, chain_transactions)?
        .into_iter()
        .find(|candidate| candidate.note.value().inner() >= amount)
        .ok_or_else(|| "wallet has no spendable Orchard note with sufficient value".to_string())?;
    let change = spendable.note.value().inner() - amount;
    let bundle_version = BundleVersion::orchard_v2();
    let anchor = Option::from(Anchor::from_bytes(pool.root()?))
        .ok_or_else(|| "invalid Orchard pool root".to_string())?;
    let mut builder = Builder::new(
        BundleType::DEFAULT,
        bundle_version,
        bundle_version.default_flags(),
        anchor,
    )
    .map_err(|error| format!("could not create Orchard bundle builder: {error}"))?;
    builder
        .add_spend(viewing_key.clone(), spendable.note, spendable.merkle_path)
        .map_err(|error| format!("could not add Orchard spend: {error}"))?;
    builder
        .add_output(None, recipient, NoteValue::from_raw(amount), [0; 512])
        .map_err(|error| format!("could not add Orchard recipient output: {error}"))?;
    if change > 0 {
        builder
            .add_change_output(
                viewing_key,
                None,
                FullViewingKey::from(&spending_key).address_at(0u32, Scope::External),
                NoteValue::from_raw(change),
                [0; 512],
            )
            .map_err(|error| format!("could not add Orchard change output: {error}"))?;
    }

    let bundle = prove_builder(builder, bundle_version)?;
    let spend_authorizing_key = SpendAuthorizingKey::from(&spending_key);
    finish_orchard_bundle(bundle, &[spend_authorizing_key])
}

fn prove_builder(
    builder: Builder,
    bundle_version: BundleVersion,
) -> Result<
    orchard::bundle::Bundle<InProgress<OrchardProof, Unauthorized>, ZatBalance>,
    String,
> {
    let mut rng = UnwrapErr(SysRng);
    let (bundle, _) = builder
        .build::<ZatBalance>(&mut rng)
        .map_err(|error| format!("could not build Orchard bundle: {error}"))?
        .ok_or_else(|| "Orchard builder produced no bundle".to_string())?;
    let circuit_version = bundle_version.circuit_version();
    let proving_key = ORCHARD_PROVING_KEY.get_or_init(|| ProvingKey::build(circuit_version));
    bundle
        .create_proof(proving_key, rng)
        .map_err(|error| format!("could not create Orchard proof: {error}"))
}

fn finish_orchard_bundle(
    bundle: orchard::bundle::Bundle<InProgress<OrchardProof, Unauthorized>, ZatBalance>,
    spend_keys: &[SpendAuthorizingKey],
) -> Result<Vec<u8>, String> {
    let data = TransactionData::<OrchardBuildAuthorization>::from_parts(
        TxVersion::V5,
        ORCHARD_BRANCH_ID,
        ORCHARD_CHAIN_LOCK_TIME,
        BlockHeight::from(0),
        None,
        None,
        None,
        Some(bundle.clone()),
    );
    let sighash = *PrecomputedSighashData::new(data)
        .signature_hash(&SignableInput::Shielded)
        .as_ref();
    let bundle = bundle
        .apply_signatures(UnwrapErr(SysRng), sighash, spend_keys)
        .map_err(|error| format!("could not authorize Orchard bundle: {error}"))?;
    let transaction = TransactionData::<Authorized>::from_parts(
        TxVersion::V5,
        ORCHARD_BRANCH_ID,
        ORCHARD_CHAIN_LOCK_TIME,
        BlockHeight::from(0),
        None,
        None,
        None,
        Some(bundle),
    )
    .freeze()
    .map_err(|error| format!("could not finalize Orchard transaction: {error}"))?;
    let mut bytes = Vec::new();
    transaction
        .write(&mut bytes)
        .map_err(|error| format!("could not serialize Orchard transaction: {error}"))?;
    Ok(bytes)
}

fn verified_orchard_bundle(
    bytes: &[u8],
) -> Result<orchard::bundle::Bundle<orchard::bundle::Authorized, ZatBalance>, String> {
    if bytes.is_empty() || bytes.len() > MAX_SHIELDED_TRANSACTION_SIZE {
        return Err(format!(
            "shielded transaction size must be between 1 and {MAX_SHIELDED_TRANSACTION_SIZE} bytes"
        ));
    }

    let mut reader = Cursor::new(bytes);
    let transaction = Transaction::read(&mut reader, ORCHARD_BRANCH_ID)
        .map_err(|error| format!("invalid Orchard transaction encoding: {error}"))?;
    if reader.position() as usize != bytes.len() {
        return Err("shielded transaction has trailing bytes".to_string());
    }

    let data = transaction.into_data();
    if data.version() != TxVersion::V5
        || data.consensus_branch_id() != ORCHARD_BRANCH_ID
        || data.lock_time() != ORCHARD_CHAIN_LOCK_TIME
        || data.transparent_bundle().is_some()
        || data.sprout_bundle().is_some()
        || data.sapling_bundle().is_some()
        || data.ironwood_bundle().is_some()
    {
        return Err("transaction must contain only an Orchard V5 bundle".to_string());
    }

    let bundle = data
        .orchard_bundle()
        .cloned()
        .ok_or_else(|| "transaction does not contain an Orchard bundle".to_string())?;
    let data = data.map_authorization::<ShieldedSighashAuthorization>(NoTransparentBundle, (), ());
    let sighash_data = PrecomputedSighashData::new(data);
    let sighash = *sighash_data
        .signature_hash(&SignableInput::Shielded)
        .as_ref();
    let circuit_version: OrchardCircuitVersion = bundle.bundle_version().circuit_version();
    let verifying_key = ORCHARD_VERIFYING_KEY
        .get_or_init(|| VerifyingKey::build(circuit_version));
    if verifying_key.circuit_version() != circuit_version {
        return Err("unsupported Orchard circuit version for this chain".to_string());
    }

    let mut validator = BatchValidator::new(verifying_key);
    validator
        .add_bundle(&bundle, sighash)
        .map_err(|error| format!("unsupported Orchard bundle: {error}"))?;
    if !validator.validate(UnwrapErr(SysRng)) {
        return Err("invalid Orchard proof or authorization signature".to_string());
    }

    Ok(bundle)
}

pub fn verify_orchard_transaction(bytes: &[u8]) -> Result<VerifiedOrchardTransaction, String> {
    let bundle = verified_orchard_bundle(bytes)?;
    Ok(VerifiedOrchardTransaction {
        anchor: bundle.anchor().to_bytes(),
        value_balance: (*bundle.value_balance()).into(),
        nullifiers: bundle
            .actions()
            .iter()
            .map(|action| action.nullifier().to_bytes())
            .collect(),
        note_commitments: bundle
            .actions()
            .iter()
            .map(|action| action.cmx().to_bytes())
            .collect(),
    })
}

pub fn orchard_circuit_version() -> OrchardCircuitVersion {
    OrchardCircuitVersion::FixedPostNu6_2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_or_oversized_input() {
        assert!(verify_orchard_transaction(&[]).is_err());
        assert!(verify_orchard_transaction(&vec![0; MAX_SHIELDED_TRANSACTION_SIZE + 1]).is_err());
    }

    #[test]
    fn rejects_malformed_transaction_encoding() {
        assert!(verify_orchard_transaction(&[0; 8]).is_err());
    }

    #[test]
    fn pool_state_round_trips_and_recomputes_anchor_history() {
        let mut pool = OrchardPoolState::new();
        let genesis_anchor = pool.root().unwrap();
        let commitment = [0; 32];
        assert!(Option::<ExtractedNoteCommitment>::from(
            ExtractedNoteCommitment::from_bytes(&commitment)
        )
        .is_some());
        pool.apply_verified(VerifiedOrchardTransaction {
            anchor: genesis_anchor,
            value_balance: 0,
            nullifiers: vec![[1; 32]],
            note_commitments: vec![commitment],
        }, 0)
        .unwrap();

        let restored: OrchardPoolState =
            serde_json::from_slice(&serde_json::to_vec(&pool).unwrap()).unwrap();
        assert_eq!(restored, pool);
        assert_eq!(restored.nullifier_count(), 1);
        assert!(restored.validate().is_ok());
        assert_ne!(restored.root().unwrap(), genesis_anchor);
    }

    #[test]
    fn pool_rejects_replayed_nullifier_atomically() {
        let mut pool = OrchardPoolState::new();
        let genesis_anchor = pool.root().unwrap();
        let transaction = VerifiedOrchardTransaction {
            anchor: genesis_anchor,
            value_balance: 0,
            nullifiers: vec![[2; 32]],
            note_commitments: vec![[0; 32]],
        };
        pool.apply_verified(transaction.clone(), 0).unwrap();
        let before = pool.clone();

        assert!(pool.apply_verified(transaction, 0).is_err());
        assert_eq!(pool, before);
    }

    #[test]
    fn pool_rejects_unknown_anchor_without_mutation() {
        let mut pool = OrchardPoolState::new();
        let before = pool.clone();

        assert!(pool
            .apply_verified(VerifiedOrchardTransaction {
                anchor: [9; 32],
                value_balance: 0,
                nullifiers: vec![[3; 32]],
                note_commitments: vec![[0; 32]],
            }, 0)
            .is_err());
        assert_eq!(pool, before);
    }

    #[test]
    fn merkle_paths_reconstruct_the_orchard_frontier_root() {
        let commitments: Vec<_> = (0..5)
            .map(|value| {
                let mut bytes = [0; 32];
                bytes[0] = value;
                bytes
            })
            .collect();
        let root = frontier_from_commitments(&commitments)
            .unwrap()
            .root()
            .to_bytes();

        for (position, bytes) in commitments.iter().enumerate() {
            let commitment = Option::<ExtractedNoteCommitment>::from(
                ExtractedNoteCommitment::from_bytes(bytes),
            )
            .unwrap();
            let path = merkle_path_for_commitments(&commitments, position).unwrap();
            assert_eq!(path.root(commitment).to_bytes(), root);
        }
    }

    #[test]
    fn deposit_signature_binds_funder_amount_and_orchard_transaction() {
        let funder = Wallet::new("deposit-signature-funder");
        let mut deposit = ShieldedDeposit::sign(&funder, 10, vec![1, 2, 3]).unwrap();
        deposit.verify().unwrap();

        deposit.amount += 1;
        assert!(deposit.verify().is_err());
        deposit.amount -= 1;
        deposit.transaction.push(4);
        assert!(deposit.verify().is_err());
    }

    #[test]
    fn orchard_wallet_builds_a_transaction_with_verified_proof_and_signatures() {
        let recipient = OrchardWallet::new();
        recipient.validate().unwrap();

        let transaction = create_shielded_deposit_transaction(recipient.address(), 25).unwrap();
        let verified = verify_orchard_transaction(&transaction).unwrap();

        assert_eq!(verified.value_balance, -25);
        assert!(!verified.nullifiers.is_empty());
        assert!(!verified.note_commitments.is_empty());

        let funder = Wallet::new("orchard-deposit-funder");
        let deposit = ShieldedDeposit::sign(&funder, 25, transaction).unwrap();
        deposit.verify().unwrap();
        let mut ledger = crate::ledger::Ledger::new();
        ledger.import_wallet(&funder).unwrap();
        let initial_root = ledger.shielded_root().unwrap();
        ledger.submit_shielded_deposit(deposit.clone()).unwrap();
        assert_eq!(ledger.pending_shielded_count(), 1);
        assert!(ledger.submit_shielded_deposit(deposit).is_err());

        ledger.mine_block().unwrap();

        assert_eq!(ledger.balance_of(&funder.address), 9_974);
        assert_ne!(ledger.shielded_root().unwrap(), initial_root);
        assert_eq!(ledger.pending_shielded_count(), 0);
        assert!(ledger.validate().is_ok());

        let second_wallet = OrchardWallet::new();
        let transfer = ledger
            .create_shielded_transfer(&recipient, second_wallet.address(), 10)
            .unwrap();
        assert_eq!(verify_orchard_transaction(&transfer).unwrap().value_balance(), 0);
        ledger.submit_shielded_transaction(transfer).unwrap();
        ledger.mine_block().unwrap();

        let third_wallet = OrchardWallet::new();
        let second_transfer = ledger
            .create_shielded_transfer(&second_wallet, third_wallet.address(), 9)
            .unwrap();
        assert_eq!(
            verify_orchard_transaction(&second_transfer)
                .unwrap()
                .value_balance(),
            0
        );
        ledger.submit_shielded_transaction(second_transfer).unwrap();
        ledger.mine_block().unwrap();

        assert_eq!(ledger.balance_of(&funder.address), 9_974);
        assert!(ledger.validate().is_ok());
    }
}