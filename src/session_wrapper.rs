use crate::trace::{build_response, TraceResponse, TracerMeter};
use anyhow::Result;
use aptos_resource_viewer::{AnnotatedMoveValue, AptosValueAnnotator};
use aptos_transaction_simulation::SimulationStateStore;
use aptos_transaction_simulation_session::Session;
use aptos_types::account_address::AccountAddress;
use aptos_types::chain_id::ChainId;
use aptos_types::on_chain_config::{FeatureFlag, Features};
use aptos_types::state_store::state_key::StateKey;
use aptos_types::state_store::TStateView;
use aptos_types::transaction::{
    AuxiliaryInfo, EntryFunction, PersistedAuxiliaryInfo, SignedTransaction, TransactionExecutable,
    TransactionOutput, TransactionPayload, TransactionPayloadInner,
};
use aptos_types::vm_status::VMStatus;
use aptos_vm::{data_cache::AsMoveResolver, AptosVM};
use aptos_vm_environment::environment::AptosEnvironment;
use aptos_vm_logging::log_schema::AdapterLogSchema;
use aptos_vm_types::module_and_script_storage::AsAptosCodeStorage;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{ModuleId, StructTag, TypeTag};
// parking_lot instead of std::sync::Mutex: a panic while holding the lock
// must not poison it — with std, every later request would panic on
// `lock().unwrap()`, turning one bad transaction into a full-server DoS
// (audit #11). Panic visibility is preserved by the server's spawn_blocking
// wrapper (JoinError -> 500 on the offending request only).
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Owns an ephemeral session directory and removes it when its work is done.
/// The random name plus atomic `create_dir` avoids predictable-name races.
struct TempSessionDir {
    path: PathBuf,
}

impl TempSessionDir {
    fn create(kind: &str) -> Result<Self> {
        for _ in 0..16 {
            let random = hex::encode(aptos_crypto::HashValue::random().to_vec());
            let path = std::env::temp_dir().join(format!("movelite-{kind}-{random}"));
            match create_private_temp_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("failed to allocate a unique temporary {kind} directory")
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSessionDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Max committed-transaction records kept for GET /transactions/by_hash.
const TX_STORE_CAP: usize = 10_000;

/// Bounded transaction record store with deterministic FIFO eviction.
///
/// `HashMap::keys().next()` (the previous eviction victim) is arbitrary, so a
/// recent transaction could be evicted before an old one. An insertion-order
/// queue alongside the map makes the oldest entry the victim.
struct TxStore {
    map: HashMap<String, serde_json::Value>,
    order: VecDeque<String>,
    cap: usize,
}

impl TxStore {
    fn with_capacity(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    fn insert(&mut self, hash: String, value: serde_json::Value) {
        // Re-inserting an existing hash (e.g. trace-commit storing the same
        // hash submit would) overwrites in place without duplicating the queue
        // entry, which would otherwise corrupt eviction order.
        if self.map.insert(hash.clone(), value).is_none() {
            self.order.push_back(hash);
        }
        while self.map.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn get(&self, hash: &str) -> Option<&serde_json::Value> {
        self.map.get(hash)
    }
}

pub struct SessionOptions {
    pub fork_url: Option<String>,
    pub fork_version: Option<u64>,
    pub chain_id: Option<u8>,
    pub session_dir: Option<PathBuf>,
    pub reset: bool,
    pub max_view_gas: Option<u64>,
}

pub struct SessionWrapper {
    inner: RwLock<Session>,
    ops_count: AtomicU64,
    tx_store: Mutex<TxStore>,
    session_path: PathBuf,
    _temp_session_dir: Option<TempSessionDir>,
    chain_id: u64,
    max_view_gas: Option<u64>,
}

impl SessionWrapper {
    pub fn new(
        session: Session,
        session_path: PathBuf,
        chain_id: u64,
        max_view_gas: Option<u64>,
    ) -> Self {
        Self {
            inner: RwLock::new(session),
            ops_count: AtomicU64::new(0),
            tx_store: Mutex::new(TxStore::with_capacity(TX_STORE_CAP)),
            session_path,
            _temp_session_dir: None,
            chain_id,
            max_view_gas,
        }
    }

    fn with_temp_dir(
        session: Session,
        temp_session_dir: TempSessionDir,
        chain_id: u64,
        max_view_gas: Option<u64>,
    ) -> Self {
        let session_path = temp_session_dir.path().to_path_buf();
        Self {
            inner: RwLock::new(session),
            ops_count: AtomicU64::new(0),
            tx_store: Mutex::new(TxStore::with_capacity(TX_STORE_CAP)),
            session_path,
            _temp_session_dir: Some(temp_session_dir),
            chain_id,
            max_view_gas,
        }
    }

    pub fn fund_account(&self, address: AccountAddress, amount: u64) -> Result<()> {
        let mut session = self.inner.write();
        session.fund_account(address, amount)?;
        self.next_version();
        Ok(())
    }

    pub fn execute_view_function(
        &self,
        module_id: ModuleId,
        function_name: Identifier,
        ty_args: Vec<TypeTag>,
        args: Vec<Vec<u8>>,
    ) -> Result<Vec<serde_json::Value>> {
        let session = self.inner.read();
        let output = AptosVM::execute_view_function(
            session.state_store(),
            module_id.clone(),
            function_name.clone(),
            ty_args.clone(),
            args,
            self.max_view_gas.unwrap_or(u64::MAX),
        );
        let values = output.values.map_err(|e| anyhow::anyhow!(e))?;
        let annotator = AptosValueAnnotator::new(session.state_store());
        annotator
            .view_function_returns(&module_id, &function_name, &ty_args, &values)?
            .into_iter()
            .map(|value| Ok(aptos_api_types::MoveValue::try_from(value)?.json()?))
            .collect()
    }

    pub fn view_resource(
        &self,
        account_addr: AccountAddress,
        resource_tag: &StructTag,
    ) -> Result<Option<serde_json::Value>> {
        let session = self.inner.read();
        let state_key = StateKey::resource(&account_addr, resource_tag)?;
        match session.state_store().get_state_value_bytes(&state_key)? {
            Some(bytes) => {
                let annotator = AptosValueAnnotator::new(session.state_store());
                let value =
                    AnnotatedMoveValue::Struct(annotator.view_resource(resource_tag, &bytes)?);
                Ok(Some(aptos_api_types::MoveValue::try_from(value)?.json()?))
            }
            None => Ok(None),
        }
    }

    /// Executes a transaction and records it for GET /transactions/by_hash,
    /// holding the session lock across the whole execute -> assign-version ->
    /// store sequence so a concurrent submit can't interleave between the
    /// commit and its bookkeeping (audit #10). Executing the txn and then bumping `ops_count` /
    /// `store_transaction` as separate calls would NOT be atomic — each takes
    /// its own lock, letting a concurrent submit interleave — which is the bug
    /// this method exists to avoid. Lock order inner -> ops_count -> tx_store
    /// matches `execute_transaction_traced_commit`.
    pub fn execute_and_record(&self, txn: SignedTransaction) -> Result<()> {
        let record_seed = CommittedRecordSeed::from_transaction(&txn);
        let tx_hash = record_seed.hash.clone();
        let mut session = self.inner.write();
        let (vm_status, output) = session.execute_transaction(txn)?;
        let version = self.next_version();
        let gas_used = output.gas_used();
        let success = vm_status == VMStatus::Executed;
        let vm_status = if success {
            "Executed successfully".to_string()
        } else {
            format!("{:?}", vm_status)
        };
        let record = record_seed.build(success, &vm_status, gas_used, version);
        self.tx_store.lock().insert(tx_hash, record);
        Ok(())
    }

    pub fn simulate_transaction(
        &self,
        txn: SignedTransaction,
    ) -> Result<(VMStatus, TransactionOutput)> {
        let session = self.inner.read();
        execute_uncommitted(&session, &txn)
    }

    /// Executes a transaction through the instrumented (tracing) VM path and
    /// returns the Foundry-style call trace.
    ///
    /// - `commit == false` (default): runs directly against a read-only view of
    ///   the session and discards the output — never mutates state.
    /// - `commit == true`: runs on the live session and commits the write set in
    ///   a single pass (same state effect as `submit`), so callers get the trace
    ///   tree AND the committed result without re-executing.
    pub fn execute_transaction_traced(
        &self,
        txn: SignedTransaction,
        commit: bool,
    ) -> Result<TraceResponse> {
        if commit {
            self.execute_transaction_traced_commit(txn)
        } else {
            self.execute_transaction_traced_dry(txn)
        }
    }

    fn execute_transaction_traced_dry(&self, txn: SignedTransaction) -> Result<TraceResponse> {
        let session = self.inner.read();
        let (_output, response) = trace_on(&session, &txn)?;
        Ok(response)
    }

    fn execute_transaction_traced_commit(&self, txn: SignedTransaction) -> Result<TraceResponse> {
        // Hold the session lock across the commit AND the version/record
        // bookkeeping so the stored `version`, the by_hash record, and the
        // `x-aptos-ledger-version` headers can't be reordered by a concurrent
        // committing request. (Lock order inner -> ops_count/tx_store is safe: no
        // path takes them in the reverse order.) The instrumented run is held
        // under the lock for its whole duration — this is intentionally not a
        // fast path.
        let record_seed = CommittedRecordSeed::from_transaction(&txn);
        let mut session = self.inner.write();
        let (output, response) = trace_on(&session, &txn)?;
        if let Some(output) = output {
            // Executed (kept): commit the write set (gas + state) like `submit`,
            // regardless of success — aborted txns still consume gas and bump the
            // sequence number. Then mirror submit's bookkeeping so
            // GET /transactions/by_hash resolves the committed trace.
            session.commit_write_set(output.write_set())?;
            let version = self.next_version();
            let record = record_seed.build(
                response.success,
                &response.vm_status,
                response.gas_used,
                version,
            );
            self.store_transaction(response.txn_hash.clone(), record);
        }
        // None = discarded by validation: never executed; nothing to commit or store.
        Ok(response)
    }

    pub fn store_transaction(&self, hash: String, result: serde_json::Value) {
        let mut store = self.tx_store.lock();
        store.insert(hash, result);
    }

    pub fn get_transaction(&self, hash: &str) -> Option<serde_json::Value> {
        let store = self.tx_store.lock();
        store.get(hash).cloned()
    }

    pub fn get_module_bytes(&self, addr: AccountAddress, name: &str) -> Result<Option<Vec<u8>>> {
        let session = self.inner.read();
        let module_id = ModuleId::new(addr, Identifier::new(name)?);
        let state_key = StateKey::module_id(&module_id);
        match session.state_store().get_state_value_bytes(&state_key) {
            Ok(Some(bytes)) => Ok(Some(bytes.to_vec())),
            Ok(None) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("Failed to read module: {:?}", e)),
        }
    }

    /// Whether the on-chain `DEFAULT_ACCOUNT_RESOURCE` feature (AIP-115) is
    /// enabled. A real node uses it to decide between synthesizing a stateless
    /// account and returning 404 for accounts without `0x1::account::Account`;
    /// GET /v1/accounts mirrors that. A missing `Features` resource (very old
    /// forked networks) counts as disabled.
    pub fn is_default_account_resource_enabled(&self) -> Result<bool> {
        let session = self.inner.read();
        let features_tag = StructTag {
            address: AccountAddress::ONE,
            module: Identifier::new("features")?,
            name: Identifier::new("Features")?,
            type_args: vec![],
        };
        let state_key = StateKey::resource(&AccountAddress::ONE, &features_tag)
            .map_err(|e| anyhow::anyhow!("Failed to build Features state key: {:?}", e))?;
        match session.state_store().get_state_value_bytes(&state_key) {
            Ok(Some(bytes)) => {
                let features: Features = bcs::from_bytes(&bytes)?;
                Ok(features.is_enabled(FeatureFlag::DEFAULT_ACCOUNT_RESOURCE))
            }
            Ok(None) => Ok(false),
            Err(e) => Err(anyhow::anyhow!("Failed to read Features resource: {:?}", e)),
        }
    }

    pub fn get_chain_id(&self) -> u64 {
        self.chain_id
    }

    pub fn get_ops_count(&self) -> u64 {
        self.ops_count.load(Ordering::Acquire)
    }

    fn next_version(&self) -> u64 {
        self.ops_count.fetch_add(1, Ordering::AcqRel) + 1
    }
}

pub fn create_session(options: SessionOptions) -> Result<SessionWrapper> {
    let parsed_fork_url = options
        .fork_url
        .as_deref()
        .map(parse_fork_url)
        .transpose()?;
    let (session_path, temp_session_dir) = match options.session_dir {
        Some(path) => (path, None),
        None => {
            let temp_dir = TempSessionDir::create("session")?;
            (temp_dir.path().to_path_buf(), Some(temp_dir))
        }
    };

    if session_path.exists() {
        validate_session_path(&session_path)?;
    }

    if options.reset && session_path.exists() {
        validate_reset_target(&session_path)?;
        std::fs::remove_dir_all(&session_path)?;
    }

    if !session_path.exists() {
        create_private_dir(&session_path)?;
    }

    let session = if session_path.join("config.json").exists() {
        eprintln!("Loading session from {}...", session_path.display());
        Session::load(&session_path)?
    } else {
        if session_path.exists() && session_path.read_dir()?.next().is_some() {
            anyhow::bail!(
                "Session directory {} exists but is not a valid movelite session. Use --reset to replace it.",
                session_path.display()
            );
        }

        match parsed_fork_url {
            Some(parsed_url) => {
                eprintln!(
                    "Forking from {}...",
                    redact_url_for_log(parsed_url.as_str())
                );
                let fork_version = options.fork_version.unwrap_or(0);
                Session::init_with_remote_state(&session_path, parsed_url, fork_version, None)?
            }
            None => {
                eprintln!("Initializing with clean genesis...");
                Session::init(&session_path)?
            }
        }
    };

    if let Some(chain_id) = options.chain_id {
        if chain_id == 0 {
            anyhow::bail!("--chain-id must be greater than 0");
        }
        session.state_store().set_chain_id(ChainId::new(chain_id))?;
    }

    let chain_id = session.state_store().get_chain_id()?.id() as u64;
    eprintln!("Session ready at {}.", session_path.display());
    Ok(match temp_session_dir {
        Some(temp_dir) => {
            SessionWrapper::with_temp_dir(session, temp_dir, chain_id, options.max_view_gas)
        }
        None => SessionWrapper::new(session, session_path, chain_id, options.max_view_gas),
    })
}

/// Execute with the production gas meter without applying the resulting write
/// set. Simulation and dry tracing therefore avoid a filesystem snapshot while
/// preserving the exact VM result.
fn execute_uncommitted(
    session: &Session,
    txn: &SignedTransaction,
) -> Result<(VMStatus, TransactionOutput)> {
    let state_store = session.state_store();
    let env = AptosEnvironment::new(state_store);
    let vm = AptosVM::new(&env, state_store);
    let log_context = AdapterLogSchema::new(state_store.id(), 0);
    let resolver = state_store.as_move_resolver();
    let code_storage = state_store.as_aptos_code_storage(&env);
    let (vm_status, vm_output) = vm.execute_user_transaction(
        &resolver,
        &code_storage,
        txn,
        &log_context,
        &AuxiliaryInfo::new(
            PersistedAuxiliaryInfo::V1 {
                transaction_index: 0,
            },
            None,
        ),
    );
    let output = vm_output.try_materialize_into_transaction_output(&resolver)?;
    Ok((vm_status, output))
}

/// Entry point extracted from the transaction payload (the entry function
/// produces no `charge_call`, so the tracer must be pre-seeded with it).
enum EntryPoint {
    Function {
        module: ModuleId,
        function: Identifier,
        ty_args: Vec<TypeTag>,
        user_arg_count: usize,
    },
    Script {
        user_arg_count: usize,
    },
    Unknown,
}

impl EntryPoint {
    fn stub(&self) -> crate::trace::CallNode {
        match self {
            Self::Function {
                module,
                function,
                ty_args,
                ..
            } => crate::trace::entry_stub(
                Some(module.clone()),
                Some(function.clone()),
                ty_args.clone(),
            ),
            Self::Script { .. } | Self::Unknown => crate::trace::entry_stub(None, None, vec![]),
        }
    }
}

fn extract_entry(txn: &SignedTransaction) -> EntryPoint {
    fn from_ef(ef: &EntryFunction) -> EntryPoint {
        EntryPoint::Function {
            module: ef.module().clone(),
            function: ef.function().to_owned(),
            ty_args: ef.ty_args().to_vec(),
            user_arg_count: ef.args().len(),
        }
    }
    // For scripts, the user args are the `Script::args()` (signers are injected
    // separately and not counted there), so stripping leading signers works the
    // same way as for entry functions.
    fn script_entry(user_arg_count: usize) -> EntryPoint {
        EntryPoint::Script { user_arg_count }
    }
    match txn.payload() {
        TransactionPayload::EntryFunction(ef) => from_ef(ef),
        TransactionPayload::Script(s) => script_entry(s.args().len()),
        TransactionPayload::Payload(TransactionPayloadInner::V1 { executable, .. }) => {
            match executable {
                TransactionExecutable::EntryFunction(ef) => from_ef(ef),
                TransactionExecutable::Script(s) => script_entry(s.args().len()),
                _ => EntryPoint::Unknown,
            }
        }
        _ => EntryPoint::Unknown,
    }
}

/// Replicates `Session::execute_transaction`'s VM wiring (session.rs:271-293)
/// but routes through `execute_user_transaction_with_modified_gas_meter` with a
/// `TracerMeter`, preserving production gas behavior.
///
/// Returns `(Some(output), response)` for an executed (kept) transaction so the
/// caller can commit the write set, or `(None, response)` for a transaction
/// discarded by validation/prologue (bad sequence number, expired, insufficient
/// gas for the intrinsic, …) — which never executed, so there is nothing to
/// commit. The discard still yields a structured response (entry frame only,
/// `success:false`) rather than an error, mirroring `submit_transaction`.
fn trace_on(
    session: &Session,
    txn: &SignedTransaction,
) -> Result<(Option<TransactionOutput>, TraceResponse)> {
    let tx_hash = format!("0x{}", hex::encode(txn.committed_hash().to_vec()));
    let entry = extract_entry(txn);

    let state_store = session.state_store();
    let env = AptosEnvironment::new(state_store);
    let vm = AptosVM::new(&env, state_store);
    let log_context = AdapterLogSchema::new(state_store.id(), 0);
    let resolver = state_store.as_move_resolver();
    let code_storage = state_store.as_aptos_code_storage(&env);

    let aux = AuxiliaryInfo::new(
        PersistedAuxiliaryInfo::V1 {
            transaction_index: 0,
        },
        None,
    );

    let exec = vm.execute_user_transaction_with_modified_gas_meter(
        &resolver,
        &code_storage,
        txn,
        &log_context,
        |prod| match &entry {
            EntryPoint::Function {
                module,
                function,
                ty_args,
                user_arg_count,
            } => TracerMeter::new_function(
                prod,
                module.clone(),
                function.clone(),
                ty_args.clone(),
                *user_arg_count,
            ),
            EntryPoint::Script { user_arg_count } => TracerMeter::new_script(prod, *user_arg_count),
            EntryPoint::Unknown => TracerMeter::new_unknown(prod),
        },
        &aux,
    );

    let (vm_status, vm_output, meter) = match exec {
        Ok(triple) => triple,
        Err(status) => {
            // Discarded before execution — return a structured response (entry
            // frame only), not an error.
            let root = entry.stub();
            let response = build_response(tx_hash, &status, 0, root, vec![]);
            return Ok((None, response));
        }
    };

    let txn_output = vm_output
        .try_materialize_into_transaction_output(&resolver)
        .map_err(|status| anyhow::anyhow!("failed to materialize trace output: {:?}", status))?;
    let gas_used = txn_output.gas_used();

    let (mut root, abort_stack) = meter.finish();

    // Decode per-frame event payloads (TypeTag + BCS) to named JSON, using the
    // same annotator the REST API uses for resources/events. Falls back to hex.
    let annotator = aptos_resource_viewer::AptosValueAnnotator::new(state_store);
    let decode = |tag: &TypeTag, blob: &[u8]| -> serde_json::Value {
        let decoded: anyhow::Result<serde_json::Value> = annotator
            .view_value(tag, blob)
            .and_then(|av| Ok(aptos_api_types::MoveValue::try_from(av)?))
            .and_then(|mv| mv.json());
        decoded.unwrap_or_else(|_| serde_json::Value::String(format!("0x{}", hex::encode(blob))))
    };
    crate::trace::decode_events_in_tree(&mut root, &decode);

    let response = build_response(tx_hash, &vm_status, gas_used, root, abort_stack);
    Ok((Some(txn_output), response))
}

struct CommittedRecordSeed {
    hash: String,
    sender: String,
    sequence_number: String,
    max_gas_amount: String,
    gas_unit_price: String,
    expiration_timestamp_secs: String,
}

impl CommittedRecordSeed {
    fn from_transaction(txn: &SignedTransaction) -> Self {
        Self {
            hash: format!("0x{}", hex::encode(txn.committed_hash().to_vec())),
            sender: format!("0x{}", hex::encode(txn.sender().to_vec())),
            sequence_number: txn.sequence_number().to_string(),
            max_gas_amount: txn.max_gas_amount().to_string(),
            gas_unit_price: txn.gas_unit_price().to_string(),
            expiration_timestamp_secs: txn.expiration_timestamp_secs().to_string(),
        }
    }

    fn build(
        &self,
        success: bool,
        vm_status: &str,
        gas_used: u64,
        version: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "user_transaction",
            "hash": self.hash,
            "success": success,
            "vm_status": vm_status,
            "version": version.to_string(),
            "sender": self.sender,
            "sequence_number": self.sequence_number,
            "max_gas_amount": self.max_gas_amount,
            "gas_unit_price": self.gas_unit_price,
            "expiration_timestamp_secs": self.expiration_timestamp_secs,
            "gas_used": gas_used.to_string(),
            "timestamp": "0"
        })
    }
}

fn parse_fork_url(raw: &str) -> Result<url::Url> {
    let parsed = url::Url::parse(raw)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        anyhow::bail!("--fork-url must use http or https")
    }
    Ok(parsed)
}

fn validate_session_path(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "session directory must not be a symbolic link: {}",
            path.display()
        );
    }
    if !metadata.is_dir() {
        anyhow::bail!("session path is not a directory: {}", path.display());
    }
    Ok(())
}

fn validate_reset_target(path: &Path) -> Result<()> {
    validate_session_path(path)?;
    let target = std::fs::canonicalize(path)?;
    let cwd = std::fs::canonicalize(std::env::current_dir()?)?;
    if target.parent().is_none() || cwd.starts_with(&target) {
        anyhow::bail!(
            "refusing to reset root, the current directory, or one of its ancestors: {}",
            path.display()
        );
    }

    let mut entries = std::fs::read_dir(path)?;
    if entries.next().is_none() {
        return Ok(());
    }
    Session::load(path).map_err(|error| {
        anyhow::anyhow!(
            "refusing to reset non-empty directory that is not a valid movelite session ({}): {error}",
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn create_private_temp_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_temp_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

fn redact_url_for_log(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.to_string()
        }
        Err(_) => "<invalid url>".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_record_has_expected_wire_shape() {
        let seed = CommittedRecordSeed {
            hash: "0xabc".into(),
            sender: "0x1".into(),
            sequence_number: "2".into(),
            max_gas_amount: "3".into(),
            gas_unit_price: "4".into(),
            expiration_timestamp_secs: "5".into(),
        };
        assert_eq!(
            seed.build(true, "Executed successfully", 6, 7),
            serde_json::json!({
                "type": "user_transaction", "hash": "0xabc", "success": true,
                "vm_status": "Executed successfully", "version": "7", "sender": "0x1",
                "sequence_number": "2", "max_gas_amount": "3", "gas_unit_price": "4",
                "expiration_timestamp_secs": "5", "gas_used": "6", "timestamp": "0"
            })
        );
    }

    #[test]
    fn tx_store_evicts_oldest_first() {
        let mut store = TxStore::with_capacity(2);
        store.insert("h1".to_string(), serde_json::json!(1));
        store.insert("h2".to_string(), serde_json::json!(2));
        store.insert("h3".to_string(), serde_json::json!(3));
        assert!(store.get("h1").is_none(), "oldest entry must be evicted");
        assert!(store.get("h2").is_some());
        assert!(store.get("h3").is_some());
    }

    #[test]
    fn tx_store_reinsert_overwrites_without_evicting() {
        let mut store = TxStore::with_capacity(2);
        store.insert("h1".to_string(), serde_json::json!(1));
        store.insert("h2".to_string(), serde_json::json!(2));
        // Same key again: overwrite, no phantom queue entry, no eviction.
        store.insert("h2".to_string(), serde_json::json!(22));
        assert_eq!(store.get("h1"), Some(&serde_json::json!(1)));
        assert_eq!(store.get("h2"), Some(&serde_json::json!(22)));
        // A genuinely new key now evicts h1 (the true oldest), not h2.
        store.insert("h3".to_string(), serde_json::json!(3));
        assert!(store.get("h1").is_none());
        assert_eq!(store.get("h2"), Some(&serde_json::json!(22)));
    }

    #[test]
    fn fork_url_accepts_only_http_transports() {
        assert!(parse_fork_url("https://example.test/v1").is_ok());
        assert!(parse_fork_url("http://127.0.0.1:8080/v1").is_ok());
        assert!(parse_fork_url("file:///etc/passwd").is_err());
        assert!(parse_fork_url("ftp://example.test/state").is_err());
        assert!(parse_fork_url("not a url").is_err());
    }

    #[test]
    fn reset_accepts_empty_or_valid_session_directory() -> Result<()> {
        let empty = TempSessionDir::create("test-reset-empty")?;
        validate_reset_target(empty.path())?;

        let valid = TempSessionDir::create("test-reset-valid")?;
        Session::init(valid.path())?;
        validate_reset_target(valid.path())?;
        Ok(())
    }

    #[test]
    fn reset_rejects_unrecognized_nonempty_directory_and_cwd() -> Result<()> {
        let unrelated = TempSessionDir::create("test-reset-unrelated")?;
        std::fs::write(unrelated.path().join("important.txt"), "keep me")?;
        assert!(validate_reset_target(unrelated.path()).is_err());
        assert!(validate_reset_target(&std::env::current_dir()?).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn session_path_rejects_symbolic_links() -> Result<()> {
        use std::os::unix::fs::symlink;

        let target = TempSessionDir::create("test-session-target")?;
        let parent = TempSessionDir::create("test-session-link")?;
        let link = parent.path().join("session");
        symlink(target.path(), &link)?;
        assert!(validate_session_path(&link).is_err());
        assert!(validate_reset_target(&link).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn temporary_directories_are_private() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempSessionDir::create("test-private")?;
        let mode = std::fs::metadata(temp.path())?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        Ok(())
    }
}
