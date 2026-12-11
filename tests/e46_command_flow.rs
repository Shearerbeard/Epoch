//! The consumer-shaped command flow over `execute` and `load` (card
//! E46's integration surface): a consumer's own account decider runs
//! its commands against one stream per backend, and a standalone
//! projection reads the balance back. The consumer defines the
//! domain, the commands, and the read model; the crate supplies the
//! loop, the fold, and the store.

#![cfg(any(feature = "in_memory", feature = "sqlite"))]

use serde::{Deserialize, Serialize};

use epoch::decider::{DeciderWithContext, Event, Evolver};
use epoch::streams::command::{execute, load, CommandError, CommitReceipt};
use epoch::streams::{EventMetadata, EventStreams, RetryPolicy, StreamSequence, StreamVersion};

/// The consumer's account id; one stream key per account.
const ACCOUNT: &str = "acct-7";

/// The consumer's own committed history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum LedgerEvent {
    Opened,
    Deposited(u64),
    Withdrawn(u64),
}

impl Event for LedgerEvent {
    type EntityId = String;

    fn event_type(&self) -> String {
        match self {
            LedgerEvent::Opened => "opened".to_owned(),
            LedgerEvent::Deposited(_) => "deposited".to_owned(),
            LedgerEvent::Withdrawn(_) => "withdrawn".to_owned(),
        }
    }

    fn get_id(&self) -> Self::EntityId {
        ACCOUNT.to_owned()
    }
}

/// The consumer's account state, evolved from an empty account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Account {
    open: bool,
    balance: u64,
}

/// The consumer's commands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LedgerCommand {
    Open,
    Deposit(u64),
    Withdraw(u64),
}

/// Why a ledger command was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LedgerError {
    AlreadyOpen,
    NotOpen,
    InsufficientFunds,
}

/// The consumer's decider: pure command handling, no side effects.
struct LedgerDecider;

impl Evolver for LedgerDecider {
    type State = Account;
    type Evt = LedgerEvent;

    fn evolve(mut state: Account, event: &LedgerEvent) -> Account {
        match event {
            LedgerEvent::Opened => state.open = true,
            LedgerEvent::Deposited(amount) => state.balance += amount,
            LedgerEvent::Withdrawn(amount) => state.balance -= amount,
        }
        state
    }
}

impl DeciderWithContext for LedgerDecider {
    type Ctx = ();
    type Cmd = LedgerCommand;
    type Err = LedgerError;

    fn decide(
        _ctx: &(),
        state: &Account,
        cmd: &LedgerCommand,
    ) -> Result<Vec<LedgerEvent>, LedgerError> {
        match cmd {
            LedgerCommand::Open if !state.open => Ok(vec![LedgerEvent::Opened]),
            LedgerCommand::Open => Err(LedgerError::AlreadyOpen),
            LedgerCommand::Deposit(_) if !state.open => Err(LedgerError::NotOpen),
            LedgerCommand::Deposit(amount) => Ok(vec![LedgerEvent::Deposited(*amount)]),
            LedgerCommand::Withdraw(_) if !state.open => Err(LedgerError::NotOpen),
            LedgerCommand::Withdraw(amount) if state.balance < *amount => {
                Err(LedgerError::InsufficientFunds)
            }
            LedgerCommand::Withdraw(amount) => Ok(vec![LedgerEvent::Withdrawn(*amount)]),
        }
    }
}

/// A read model the consumer derives from the committed history: the
/// balance alone, folded through an evolver that is not the decider's
/// own.
struct BalanceProjection;

impl Evolver for BalanceProjection {
    type State = u64;
    type Evt = LedgerEvent;

    fn evolve(balance: u64, event: &LedgerEvent) -> u64 {
        match event {
            LedgerEvent::Opened => balance,
            LedgerEvent::Deposited(amount) => balance + amount,
            LedgerEvent::Withdrawn(amount) => balance - amount,
        }
    }
}

/// The consumer flow, one backend at a time: open the account,
/// deposit under a correlation envelope, refuse an overdraw, withdraw,
/// and read the balance back through the standalone projection.
async fn the_consumer_flow<S>(store: &S)
where
    S: EventStreams<LedgerEvent, Id = String> + Send + Sync,
{
    let account = ACCOUNT.to_owned();
    let mut envelope = EventMetadata::new();
    envelope.insert("correlation", "flow-1");

    let receipt = execute::<S, LedgerDecider>(
        store,
        &account,
        Account::default(),
        &(),
        &LedgerCommand::Open,
        EventMetadata::new(),
        RetryPolicy::default(),
    )
    .await
    .expect("the account opens");
    assert!(matches!(receipt, CommitReceipt::Committed(_)));

    let receipt = execute::<S, LedgerDecider>(
        store,
        &account,
        Account::default(),
        &(),
        &LedgerCommand::Deposit(50),
        envelope,
        RetryPolicy::default(),
    )
    .await
    .expect("the deposit commits");
    assert!(matches!(receipt, CommitReceipt::Committed(_)));

    let refused = execute::<S, LedgerDecider>(
        store,
        &account,
        Account::default(),
        &(),
        &LedgerCommand::Withdraw(999),
        EventMetadata::new(),
        RetryPolicy::default(),
    )
    .await;
    assert!(matches!(
        refused,
        Err(CommandError::Rejected(LedgerError::InsufficientFunds))
    ));

    execute::<S, LedgerDecider>(
        store,
        &account,
        Account::default(),
        &(),
        &LedgerCommand::Withdraw(20),
        EventMetadata::new(),
        RetryPolicy::default(),
    )
    .await
    .expect("the withdrawal commits");

    let folded = load::<S, BalanceProjection>(store, &account, 0)
        .await
        .expect("the projection loads");
    assert_eq!(*folded.state(), 30, "50 deposited, 20 withdrawn");
    assert_eq!(
        folded.version(),
        StreamVersion::Exact(StreamSequence::new(3).expect("the flow commits three events"))
    );

    let reloaded = store
        .load_stream(&account)
        .await
        .expect("the stream re-loads");
    let records = match reloaded {
        epoch::streams::StreamState::Present(history) => history
            .into_entries()
            .into_iter()
            .map(|entry| entry.into_parts().1)
            .collect::<Vec<_>>(),
        epoch::streams::StreamState::Missing => panic!("the flow committed three events"),
    };
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[1].metadata().get("correlation"),
        Some("flow-1"),
        "the deposit's caller envelope landed stored"
    );
}

#[cfg(feature = "in_memory")]
#[tokio::test(flavor = "multi_thread")]
async fn the_consumer_flow_over_in_memory() {
    let store = epoch::streams::in_memory::InMemoryDatabase::new()
        .category::<LedgerEvent>("ledger")
        .expect("a fresh category claims its type");
    the_consumer_flow(&store).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread")]
async fn the_consumer_flow_over_sqlite() {
    let store =
        epoch::streams::sqlite::SqliteEventStreams::<String, LedgerEvent>::open_in_memory("ledger")
            .await
            .expect("a private database opens");
    store.migrate().await.expect("the schema migrates");
    the_consumer_flow(&store).await;
}
