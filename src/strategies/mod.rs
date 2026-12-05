use core::time;
use std::fmt::Debug;

use crate::{
    decider::{DeciderWithContext, Evolver},
    repository::{
        self, state::VersionedStateRepository, RepositoryVersion, StreamIdFromEvent,
        VersionedRepositoryError,
    },
};
use async_trait::async_trait;
use repository::event::VersionedEventRepositoryWithStreams;

#[async_trait]
pub trait StateFromEventRepository
where
    <Self::Ev as Evolver>::Evt: Send + Sync + Debug,
    <Self::Ev as Evolver>::State: Send + Sync + Debug,
{
    type Ev: Evolver + Send + Sync;

    async fn load<'a, Err, V>(
        initial: <Self::Ev as Evolver>::State,
        event_repository: &(impl VersionedEventRepositoryWithStreams<'a, <Self::Ev as Evolver>::Evt, Err, Version = V>
              + Send
              + Sync),
    ) -> Result<<Self::Ev as Evolver>::State, VersionedRepositoryError<Err, V>>
    where
        Err: Debug + Send + Sync,
    {
        Ok(event_repository
            .load(None)
            .await?
            .0
            .iter()
            .fold(initial, Self::Ev::evolve))
    }

    async fn load_by_id<'a, Err, StreamId, Version>(
        initial: <Self::Ev as Evolver>::State,
        event_repository: &(impl VersionedEventRepositoryWithStreams<
            'a,
            <Self::Ev as Evolver>::Evt,
            Err,
            StreamId = StreamId,
            Version = Version,
        > + Send
              + Sync),
        stream_id: &StreamId,
    ) -> Result<<Self::Ev as Evolver>::State, VersionedRepositoryError<Err, Version>>
    where
        Err: Debug + Send + Sync,
        StreamId: Send + Sync,
    {
        Ok(event_repository
            .load(Some(stream_id))
            .await?
            .0
            .iter()
            .fold(initial, Self::Ev::evolve))
    }
}

#[async_trait]
pub trait LoadDecideAppend
where
    <Self::Decide as Evolver>::State: Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Ctx: Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Cmd: Send + Sync + Debug,
    <Self::Decide as Evolver>::Evt: Clone + Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Err: Send + Sync + Debug,
{
    type Decide: DeciderWithContext + Send + Sync;

    fn to_lda_error<DecErr: Send + Sync, RepoErr: Send + Sync, Version: Send + Sync>(
        err: VersionedRepositoryError<RepoErr, Version>,
    ) -> LoadDecideAppendError<DecErr, RepoErr> {
        match err {
            VersionedRepositoryError::VersionConflict(_) => LoadDecideAppendError::VersionError,
            VersionedRepositoryError::RepoErr(e) => LoadDecideAppendError::RepositoryErr(e),
        }
    }

    async fn execute<'a, RepoErr, StreamId>(
        initial: <Self::Decide as Evolver>::State,
        event_repository: &mut (impl VersionedEventRepositoryWithStreams<
            'a,
            <Self::Decide as Evolver>::Evt,
            RepoErr,
            StreamId = StreamId,
        > + Send
                  + Sync),
        stream_id: &StreamState<StreamId>,
        ctx: &<<Self as LoadDecideAppend>::Decide as DeciderWithContext>::Ctx,
        cmd: &<<Self as LoadDecideAppend>::Decide as DeciderWithContext>::Cmd,
        retrys: Option<u32>,
    ) -> Result<
        Vec<<Self::Decide as Evolver>::Evt>,
        LoadDecideAppendError<<Self::Decide as DeciderWithContext>::Err, RepoErr>,
    >
    where
        RepoErr: Debug + Send + Sync,
        StreamId: Send
            + Sync
            + Clone
            + StreamIdFromEvent<<<Self as LoadDecideAppend>::Decide as Evolver>::Evt>,
    {
        let (initial_evts, mut version) = match stream_id {
            StreamState::New => (vec![], RepositoryVersion::NoStream),
            StreamState::Existing(sid) => event_repository
                .load(Some(sid))
                .await
                .map_err(Self::to_lda_error)?,
        };

        let mut folded = initial_evts.len();
        let mut state = initial_evts
            .iter()
            .fold(initial, <Self::Decide as Evolver>::evolve);

        for r in 1..retrys.unwrap_or(20) {
            let new_evts = <Self::Decide as DeciderWithContext>::decide(ctx, &state, cmd)
                .map_err(LoadDecideAppendError::DecideErr)?;

            let stream = match stream_id {
                StreamState::New => match new_evts.first() {
                    None => {
                        return Ok(vec![]);
                    }
                    Some(evt) => StreamId::from(evt.clone()),
                },
                StreamState::Existing(sid) => sid.clone(),
            };

            match event_repository.append(&version, &stream, &new_evts).await {
                Ok((appended_evts, _)) => return Ok(appended_evts),
                Err(VersionedRepositoryError::RepoErr(e)) => {
                    println!("Max Retries for {cmd:?}!!");
                    return Err(LoadDecideAppendError::RepositoryErr(e));
                }
                Err(VersionedRepositoryError::VersionConflict(_)) => {
                    println!("RETRY #{r} for {cmd:?}!!");
                    futures_timer::Delay::new(time::Duration::from_millis(100 * u64::from(r)))
                        .await;
                    let (lane_evts, new_version) = event_repository
                        .load(Some(&stream))
                        .await
                        .map_err(Self::to_lda_error)?;

                    // The reload returns the lane's visible history; the
                    // prefix before `folded` is already in `state`.
                    version = new_version;
                    state = lane_evts[folded..]
                        .iter()
                        .fold(state, <Self::Decide as Evolver>::evolve);
                    folded = lane_evts.len();
                }
            };
        }

        Err(LoadDecideAppendError::OccMaxRetries)
    }
}

#[async_trait]
pub trait LoadDecideAppendWithSnapshot
where
    <Self::Decide as Evolver>::State: Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Ctx: Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Cmd: Send + Sync + Debug,
    <Self::Decide as Evolver>::Evt: Clone + Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Err: Send + Sync + Debug,
{
    type Decide: DeciderWithContext + Send + Sync;
}

#[async_trait]
pub trait ReifyDecideSave
where
    <<Self as ReifyDecideSave>::Decide as DeciderWithContext>::Ctx: Send + Sync,
    <<Self as ReifyDecideSave>::Decide as DeciderWithContext>::Cmd: Send + Sync + Debug,
    <<Self as ReifyDecideSave>::Decide as DeciderWithContext>::Err: Send + Sync,
    <<Self as ReifyDecideSave>::Decide as Evolver>::Evt: Send + Sync,
    <<Self as ReifyDecideSave>::Decide as Evolver>::State: Send + Sync + Clone,
{
    type Decide: DeciderWithContext + Send + Sync;

    async fn execute_reify_decide<'a, RepoErr>(
        state_repository: &mut (impl VersionedStateRepository<'a, <Self::Decide as Evolver>::State, RepoErr>
                  + Send
                  + Sync),
        ctx: &<<Self as ReifyDecideSave>::Decide as DeciderWithContext>::Ctx,
        cmd: &<<Self as ReifyDecideSave>::Decide as DeciderWithContext>::Cmd,
        retrys: Option<u32>,
    ) -> Result<
        <Self::Decide as Evolver>::State,
        ReifyDecideSaveError<<Self::Decide as DeciderWithContext>::Err, RepoErr>,
    >
    where
        RepoErr: Send + Sync,
    {
        let (mut state, mut version) = state_repository
            .reify()
            .await
            .map_err(ReifyDecideSaveError::RepositoryErr)?;

        for r in 1..retrys.unwrap_or(20) {
            let local_state = state.clone();
            let evts = <Self::Decide as DeciderWithContext>::decide(ctx, &local_state, cmd)
                .map_err(ReifyDecideSaveError::DecideErr)?;

            let new_state = evts
                .iter()
                .fold(local_state, <Self::Decide as Evolver>::evolve);

            match state_repository.save(&version, &new_state).await {
                Ok(s) => return Ok(s),
                Err(VersionedRepositoryError::RepoErr(e)) => {
                    return Err(ReifyDecideSaveError::RepositoryErr(e))
                }
                Err(VersionedRepositoryError::VersionConflict(_)) => {
                    println!("Retry #{r} for {cmd:?} - Reload State");
                    (state, version) = state_repository
                        .reify()
                        .await
                        .map_err(ReifyDecideSaveError::RepositoryErr)?;
                }
            }
        }

        Err(ReifyDecideSaveError::OccMaxRetries)
    }
}

#[derive(Debug)]
pub struct CommandResponse<E: Debug, S: Debug, D: DeciderWithContext<State = S, Evt = E>>(
    <D as DeciderWithContext>::Cmd,
    // Never read in-crate, but it is response payload the derived Debug
    // carries; removing it would change the response contract of the
    // legacy surface, which is outside E8's style-only scope.
    #[allow(dead_code)] Vec<<D as Evolver>::Evt>,
    <D as Evolver>::State,
);

#[async_trait]
pub trait DecideEvolveWithCommandResponse
where
    <Self::Decide as Evolver>::State: Send + Sync + Debug + Clone,
    <Self::Decide as DeciderWithContext>::Ctx: Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Cmd: Send + Sync + Debug,
    <Self::Decide as Evolver>::Evt: Clone + Send + Sync + Debug,
    <Self::Decide as DeciderWithContext>::Err: Send + Sync + Debug,
{
    type Decide: DeciderWithContext + Send + Sync;

    async fn response(
        cmd: <<Self as DecideEvolveWithCommandResponse>::Decide as DeciderWithContext>::Cmd,
        state: &<<Self as DecideEvolveWithCommandResponse>::Decide as Evolver>::State,
        ctx: &<<Self as DecideEvolveWithCommandResponse>::Decide as DeciderWithContext>::Ctx,
    ) -> Result<
        CommandResponse<
            <<Self as DecideEvolveWithCommandResponse>::Decide as Evolver>::Evt,
            <<Self as DecideEvolveWithCommandResponse>::Decide as Evolver>::State,
            <Self as DecideEvolveWithCommandResponse>::Decide,
        >,
        <<Self as DecideEvolveWithCommandResponse>::Decide as DeciderWithContext>::Err,
    > {
        let evts = <Self::Decide as DeciderWithContext>::decide(ctx, state, &cmd)?;
        let state = evts
            .iter()
            .fold(state.to_owned(), <Self::Decide as Evolver>::evolve);

        Ok(CommandResponse(cmd, evts, state))
    }
}

pub enum StreamState<T> {
    New,
    Existing(T),
}

#[derive(Debug)]
pub enum LoadDecideAppendError<DecideErr: Send + Sync, RepoErr> {
    OccMaxRetries,
    VersionError,
    DecideErr(DecideErr),
    RepositoryErr(RepoErr),
}

#[derive(Debug)]
pub enum ReifyDecideSaveError<DecideErr: Send + Sync, RepoErr> {
    OccMaxRetries,
    DecideErr(DecideErr),
    RepositoryErr(RepoErr),
}

#[cfg(all(test, feature = "in_memory"))]
mod tests {
    use std::{collections::HashMap, task::Poll};

    use assert_matches::assert_matches;

    use crate::{
        decider::Event,
        repository::{
            event::VersionedEventRepositoryWithStreams,
            in_memory::{
                state::versioned::InMemoryStateRepository,
                versioned_with_streams::InMemoryEventRepository,
            },
            RepositoryVersion,
        },
        test_helpers::{
            deciders::user::{
                User, UserCommand, UserDecider, UserDeciderCtx, UserDeciderError, UserDeciderState,
                UserEvent, UserFieldError, UserId, UserName,
            },
            ValueType,
        },
    };

    use super::*;

    #[actix_rt::test]
    async fn load_decide_append_basic_function() {
        let ctx = UserDeciderCtx::new();

        let mut event_repository = InMemoryEventRepository::<UserEvent>::new("test");

        let cmd1 = UserCommand::AddUser("Mike".to_string());

        let evts = UserDecider::execute(
            UserDeciderState::default(),
            &mut event_repository,
            &StreamState::New,
            &ctx,
            &cmd1,
            None,
        )
        .await
        .expect("command_succeeds");

        let first_id = evts.first().unwrap().get_id();

        assert_matches!(
            evts.first().expect("one event"),
            UserEvent::UserAdded(User { id, name, .. }) if (&first_id == id) && (name.value() == "Mike")
        );

        let state = UserDeciderState::load_by_id(
            UserDeciderState::default(),
            &event_repository,
            &first_id.to_string(),
        )
        .await
        .expect("state is loaded");

        assert_matches!(
            state,
            UserDeciderState { users } if users == HashMap::from([(first_id,  User::new(first_id, UserName::try_from("Mike".to_string()).unwrap()))])
        );

        let cmd2 = UserCommand::AddUser("Dmitiry".to_string());
        let evts = UserDecider::execute(
            UserDeciderState::default(),
            &mut event_repository,
            &StreamState::New,
            &ctx,
            &cmd2,
            None,
        )
        .await
        .expect("command_succeeds");

        let second_id = evts.first().unwrap().get_id();

        assert_matches!(
            evts.first().expect("one event"),
            UserEvent::UserAdded(User { id, name, .. }) if (&second_id == id) && (name.value() == "Dmitiry")
        );

        let state = UserDeciderState::load_by_id(
            UserDeciderState::default(),
            &event_repository,
            &second_id.to_string(),
        )
        .await
        .expect("state is loaded");

        assert_matches!(
            state,
            UserDeciderState { users } if users == HashMap::from([(second_id,  User::new(second_id, UserName::try_from("Dmitiry".to_string()).unwrap()))])
        );

        let cmd3 = UserCommand::UpdateUserName(second_id, "Dmitiry2".to_string());
        let evts = UserDecider::execute(
            UserDeciderState::default(),
            &mut event_repository,
            &StreamState::Existing(second_id.to_string()),
            &ctx,
            &cmd3,
            None,
        )
        .await
        .expect("command_succeeds");

        assert_matches!(
            evts.first().expect("one event"),
            UserEvent::UserNameUpdated(id, name) if (id == &second_id) && (name == &UserName::try_from("Dmitiry2".to_string()).unwrap())
        );

        let state = UserDeciderState::load_by_id(
            UserDeciderState::default(),
            &event_repository,
            &second_id.to_string(),
        )
        .await
        .expect("state is loaded");

        assert_matches!(
            state,
            UserDeciderState { users } if users == HashMap::from([(second_id,  User::new(second_id, UserName::try_from("Dmitiry2".to_string()).unwrap()))])
        );

        let cmd4 = UserCommand::UpdateUserName(second_id, "DmitiryWayToLongToSucceed".to_string());

        let res = UserDecider::execute(
            UserDeciderState::default(),
            &mut event_repository,
            &StreamState::Existing(second_id.to_string()),
            &ctx,
            &cmd4,
            None,
        )
        .await;

        assert_matches!(
            res,
            Err(LoadDecideAppendError::DecideErr(UserDeciderError::UserField(UserFieldError::NameToLong(n)))) if n == "DmitiryWayToLongToSucceed"
        );

        let state = UserDeciderState::load_by_id(
            UserDeciderState::default(),
            &event_repository,
            &second_id.to_string(),
        )
        .await
        .expect("state is loaded");

        assert_matches!(
            state,
            UserDeciderState { users } if users == HashMap::from([(second_id,  User::new(second_id, UserName::try_from("Dmitiry2".to_string()).unwrap()))])
        );

        let state = UserDeciderState::load(UserDeciderState::default(), &event_repository)
            .await
            .expect("state is loaded");

        assert_matches!(
            state,
            UserDeciderState { users } if users == HashMap::from([
                (first_id, User::new(first_id, UserName::try_from("Mike".to_string()).unwrap())),
                (second_id,  User::new(second_id, UserName::try_from("Dmitiry2".to_string()).unwrap()))
                ])
        );
    }

    #[actix_rt::test]
    async fn decide_evolve_with_command_response() {
        let ctx = UserDeciderCtx::new();
        let state = UserDeciderState::default();

        let cmd1 = UserCommand::AddUser("Mike".to_string());
        let res = UserDecider::response(cmd1, &state, &ctx).await;

        assert_matches!(res, Ok(CommandResponse(UserCommand::AddUser(_), _, _)));
    }

    #[actix_rt::test]
    async fn reify_decide_save_basic_functionality() {
        let ctx = UserDeciderCtx::new();

        let mut state_repository =
            InMemoryStateRepository::<UserDeciderState>::new(UserDeciderState::default());

        let cmd1 = UserCommand::AddUser("Mike".to_string());

        let res = UserDecider::execute_reify_decide(&mut state_repository, &ctx, &cmd1, None)
            .await
            .unwrap();

        assert_eq!(res.users.len(), 1);
    }

    #[actix_rt::test]
    async fn load_decide_append_new_stream_stable_id_resumes_after_conflict() {
        let ctx = UserDeciderCtx::new();
        let mut event_repository = InMemoryEventRepository::<UserEvent>::new("new-stable");
        let user_id = 7;
        let seeded = vec![
            UserEvent::UserAdded(User::new(
                user_id,
                UserName::try_from("first").expect("valid name"),
            )),
            UserEvent::UserAdded(User::new(
                user_id,
                UserName::try_from("second").expect("valid name"),
            )),
        ];
        event_repository
            .append(&RepositoryVersion::NoStream, &user_id.to_string(), &seeded)
            .await
            .expect("lane seeded");

        let cmd = UserCommand::UpdateUserName(user_id, "final".to_string());
        let evts = UserDecider::execute(
            UserDeciderState::default(),
            &mut event_repository,
            &StreamState::New,
            &ctx,
            &cmd,
            None,
        )
        .await
        .expect("stable new stream append succeeds");

        assert_matches!(
            evts.first().expect("one event"),
            UserEvent::UserNameUpdated(id, name) if *id == user_id && name.value() == "final"
        );
    }

    /// Seeds two events on one stream, advancing the stored position to 1 so
    /// that a `StreamState::New` append at `NoStream` (index 0) really
    /// conflicts. A single stored event would still accept the append.
    async fn repo_with_two_events_on_a(
    ) -> (InMemoryEventRepository<UserEvent>, UserDeciderCtx, UserId) {
        let ctx = UserDeciderCtx::new();
        let mut repo = InMemoryEventRepository::<UserEvent>::new("retry");

        let added = UserDecider::execute(
            UserDeciderState::default(),
            &mut repo,
            &StreamState::New,
            &ctx,
            &UserCommand::AddUser("Alice".to_string()),
            None,
        )
        .await
        .expect("seed add succeeds");
        let id = added.first().expect("seed appends one event").get_id();

        UserDecider::execute(
            UserDeciderState::default(),
            &mut repo,
            &StreamState::Existing(id.to_string()),
            &ctx,
            &UserCommand::UpdateUserName(id, "Bob".to_string()),
            None,
        )
        .await
        .expect("seed update extends the same stream");

        (repo, ctx, id)
    }

    #[test]
    fn load_decide_append_uncontended_is_ready_on_first_poll() {
        let ctx = UserDeciderCtx::new();
        let mut repo = InMemoryEventRepository::<UserEvent>::new("uncontended");
        let cmd = UserCommand::AddUser("Mike".to_string());

        futures::executor::block_on(async {
            let mut fut = UserDecider::execute(
                UserDeciderState::default(),
                &mut repo,
                &StreamState::New,
                &ctx,
                &cmd,
                None,
            );
            assert_matches!(futures::poll!(&mut fut), Poll::Ready(Ok(evts)) if evts.len() == 1);
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn load_decide_append_conflict_yields_to_the_runtime() {
        let (mut repo, ctx, id) = repo_with_two_events_on_a().await;
        // B appends through its own handle and id, so it cannot ride on A.
        let mut b_repo = repo.clone();
        let b_ctx = ctx.clone();
        let cmd_a = UserCommand::UpdateUserName(id, "Carol".to_string());

        let mut fut_a = UserDecider::execute(
            UserDeciderState::default(),
            &mut repo,
            &StreamState::New,
            &ctx,
            &cmd_a,
            None,
        );
        let first_poll = futures::poll!(&mut fut_a);
        assert!(
            first_poll.is_pending(),
            "the conflict retry must yield, not block the thread"
        );

        let b_task = tokio::spawn(async move {
            UserDecider::execute(
                UserDeciderState::default(),
                &mut b_repo,
                &StreamState::New,
                &b_ctx,
                &UserCommand::AddUser("Dana".to_string()),
                None,
            )
            .await
        });
        b_task
            .await
            .expect("B task does not panic")
            .expect("B appends independently");

        let appended = fut_a.await.expect("A retries past the conflict");
        assert_eq!(appended.len(), 1);

        let (events, _) = repo
            .load(Some(&id.to_string()))
            .await
            .expect("A's history loads");
        assert_eq!(events.len(), 3);
        assert_matches!(
            events.last(),
            Some(UserEvent::UserNameUpdated(_, name)) if name.value() == "Carol"
        );
    }

    #[test]
    fn load_decide_append_conflict_retries_without_a_runtime() {
        let (mut repo, ctx, id) = futures::executor::block_on(repo_with_two_events_on_a());
        let cmd = UserCommand::UpdateUserName(id, "Carol".to_string());

        let appended = futures::executor::block_on(UserDecider::execute(
            UserDeciderState::default(),
            &mut repo,
            &StreamState::New,
            &ctx,
            &cmd,
            None,
        ))
        .expect("the backoff completes on a plain futures executor");
        assert_eq!(appended.len(), 1);

        let (events, _) = futures::executor::block_on(repo.load(Some(&id.to_string())))
            .expect("A's history loads");
        assert_eq!(events.len(), 3);
    }
}
