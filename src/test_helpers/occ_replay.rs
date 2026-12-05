//! Repository implementations share these ordered decision-state replay checks.

use std::{collections::VecDeque, convert::Infallible, fmt::Debug, sync::Mutex};

use async_trait::async_trait;

use crate::{
    decider::{DeciderWithContext, Evolver},
    repository::{
        event::VersionedEventRepositoryWithStreams, RepositoryVersion, VersionedRepositoryError,
    },
    strategies::{LoadDecideAppend, StreamState},
    test_helpers::deciders::user::{UserEvent, UserId, UserName},
};

fn updated(user_id: UserId, name: &str) -> UserEvent {
    UserEvent::UserNameUpdated(user_id, UserName::try_from(name).expect("valid user name"))
}

#[derive(Debug)]
struct ReplayState {
    applied: Vec<UserEvent>,
}

impl ReplayState {
    fn seeded(user_id: UserId) -> Self {
        Self {
            applied: vec![updated(user_id, "seed")],
        }
    }
}

struct ReplayDecider;

impl LoadDecideAppend for ReplayDecider {
    type Decide = Self;
}

impl Evolver for ReplayDecider {
    type State = ReplayState;
    type Evt = UserEvent;

    fn evolve(mut state: ReplayState, event: &UserEvent) -> ReplayState {
        state.applied.push(event.clone());
        state
    }
}

#[derive(Debug)]
struct ReplayCtx {
    user_id: UserId,
    observed: Mutex<Vec<Vec<UserEvent>>>,
}

impl ReplayCtx {
    fn new(user_id: UserId) -> Self {
        Self {
            user_id,
            observed: Mutex::new(Vec::new()),
        }
    }

    fn observed(&self) -> Vec<Vec<UserEvent>> {
        self.observed.lock().unwrap().clone()
    }
}

impl DeciderWithContext for ReplayDecider {
    type Ctx = ReplayCtx;
    type Cmd = ();
    type Err = Infallible;

    fn decide(
        ctx: &Self::Ctx,
        state: &Self::State,
        _cmd: &Self::Cmd,
    ) -> Result<Vec<Self::Evt>, Self::Err> {
        ctx.observed.lock().unwrap().push(state.applied.clone());
        Ok(vec![updated(ctx.user_id, "final")])
    }
}

struct InterposingRepository<R> {
    inner: R,
    lane: String,
    interpositions: VecDeque<Vec<UserEvent>>,
}

#[async_trait]
impl<'a, R, RepoErr, Version> VersionedEventRepositoryWithStreams<'a, UserEvent, RepoErr>
    for InterposingRepository<R>
where
    R: VersionedEventRepositoryWithStreams<
            'a,
            UserEvent,
            RepoErr,
            StreamId = String,
            Version = Version,
        > + Send
        + Sync,
    RepoErr: Debug + Send + Sync,
    Version: Send + Sync + Eq + Ord + Debug,
{
    type StreamId = String;
    type Version = Version;

    async fn load(
        &self,
        id: Option<&Self::StreamId>,
    ) -> Result<
        (Vec<UserEvent>, RepositoryVersion<Version>),
        VersionedRepositoryError<RepoErr, Version>,
    > {
        self.inner.load(id).await
    }

    async fn load_from_version(
        &self,
        version: &RepositoryVersion<Version>,
        id: Option<&Self::StreamId>,
    ) -> Result<
        (Vec<UserEvent>, RepositoryVersion<Version>),
        VersionedRepositoryError<RepoErr, Version>,
    > {
        self.inner.load_from_version(version, id).await
    }

    async fn append(
        &mut self,
        version: &RepositoryVersion<Version>,
        stream: &Self::StreamId,
        events: &Vec<UserEvent>,
    ) -> Result<
        (Vec<UserEvent>, RepositoryVersion<Version>),
        VersionedRepositoryError<RepoErr, Version>,
    >
    where
        'a: 'async_trait,
        UserEvent: 'async_trait,
    {
        if let Some(interposed) = self.interpositions.pop_front() {
            let (_, current) = self.inner.load(Some(&self.lane)).await?;
            self.inner.append(&current, &self.lane, &interposed).await?;
        }

        self.inner.append(version, stream, events).await
    }
}

pub(crate) async fn ordered_replay_spec<'a, R, RepoErr, Version>(mut repository: R)
where
    R: VersionedEventRepositoryWithStreams<
            'a,
            UserEvent,
            RepoErr,
            StreamId = String,
            Version = Version,
        > + Send
        + Sync,
    RepoErr: Debug + Send + Sync,
    Version: Send + Sync + Eq + Ord + Debug,
{
    let cases: [&[&str]; 3] = [&[], &["stale"], &["stale", "stale2"]];
    for (offset, interposed_names) in cases.into_iter().enumerate() {
        let user_id = 100 + offset;
        let lane = user_id.to_string();
        let seeded = vec![updated(user_id, "start")];
        repository
            .append(&RepositoryVersion::NoStream, &lane, &seeded)
            .await
            .expect("seed append succeeds");

        let interposed: Vec<UserEvent> = interposed_names
            .iter()
            .map(|name| updated(user_id, name))
            .collect();
        let mut wrapper = InterposingRepository {
            inner: repository,
            lane: lane.clone(),
            interpositions: interposed
                .iter()
                .cloned()
                .map(|event| vec![event])
                .collect(),
        };
        let ctx = ReplayCtx::new(user_id);
        let returned = ReplayDecider::execute(
            ReplayState::seeded(user_id),
            &mut wrapper,
            &StreamState::Existing(lane.clone()),
            &ctx,
            &(),
            None,
        )
        .await
        .expect("replay append succeeds");

        let proposal = updated(user_id, "final");
        assert_eq!(returned, [proposal.clone()]);

        let mut observed_prefix = vec![updated(user_id, "seed"), updated(user_id, "start")];
        let mut expected_observations = vec![observed_prefix.clone()];
        for event in &interposed {
            observed_prefix.push(event.clone());
            expected_observations.push(observed_prefix.clone());
        }
        assert_eq!(ctx.observed(), expected_observations);

        let mut expected_history = vec![updated(user_id, "start")];
        expected_history.extend(interposed.iter().cloned());
        expected_history.push(proposal);
        let (history, _) = wrapper
            .inner
            .load(Some(&lane))
            .await
            .expect("lane history loads");
        assert_eq!(history, expected_history);

        repository = wrapper.inner;
    }
}
