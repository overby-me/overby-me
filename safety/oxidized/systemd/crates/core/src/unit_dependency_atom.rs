//! `src/core/unit-dependency-atom.c`: what each dependency type entails.

use bitflags::bitflags;
use sd_basic::unit_def::UnitDependency;

bitflags! {
    /// The state engine acts on these, not on the dependency types themselves.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct UnitDependencyAtom: u64 {
        /// Pulls a start job for the other unit into the transaction, which
        /// fails if that is not possible.
        const PULL_IN_START = 1 << 0;
        const PULL_IN_START_IGNORED = 1 << 1;
        /// Pulls in a job that only checks that the other unit is up.
        const PULL_IN_VERIFY = 1 << 2;
        const PULL_IN_STOP = 1 << 3;
        const PULL_IN_STOP_IGNORED = 1 << 4;

        /// When our unit goes down, check the other one for StopWhenUnneeded=.
        const ADD_STOP_WHEN_UNNEEDED_QUEUE = 1 << 5;
        /// The other unit is needed for as long as ours is up.
        const PINS_STOP_WHEN_UNNEEDED = 1 << 6;

        /// Our unit has to stop when the other one goes down.
        const CANNOT_BE_ACTIVE_WITHOUT = 1 << 7;
        const ADD_CANNOT_BE_ACTIVE_WITHOUT_QUEUE = 1 << 8;

        /// Start our unit whenever it is down and the other one is up.
        const START_STEADILY = 1 << 9;
        const ADD_START_WHEN_UPHELD_QUEUE = 1 << 10;

        /// For when our unit came up or went down without a job.
        const RETROACTIVE_START_REPLACE = 1 << 11;
        const RETROACTIVE_START_FAIL = 1 << 12;
        const RETROACTIVE_STOP_ON_START = 1 << 13;
        const RETROACTIVE_STOP_ON_STOP = 1 << 14;

        /// A failed job fails the job of the other unit as well.
        const PROPAGATE_START_FAILURE = 1 << 15;
        const PROPAGATE_STOP_FAILURE = 1 << 16;
        /// The same if the start succeeded, but left our unit inactive.
        const PROPAGATE_INACTIVE_START_AS_FAILURE = 1 << 17;
        /// Stopping or restarting our unit does the same to the other one.
        const PROPAGATE_STOP = 1 << 18;
        /// Like `PROPAGATE_STOP`, but turns a start job already in the
        /// transaction into a restart job.
        const PROPAGATE_STOP_GRACEFUL = 1 << 19;

        const ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE = 1 << 20;
        const DEFAULT_TARGET_DEPENDENCIES = 1 << 21;

        // These correspond to the dependency type of the same name.
        const ON_FAILURE = 1 << 22;
        const ON_SUCCESS = 1 << 23;
        const ON_FAILURE_OF = 1 << 24;
        const ON_SUCCESS_OF = 1 << 25;
        const BEFORE = 1 << 26;
        const AFTER = 1 << 27;
        const TRIGGERS = 1 << 28;
        const TRIGGERED_BY = 1 << 29;
        const PROPAGATES_RELOAD_TO = 1 << 30;
        const JOINS_NAMESPACE_OF = 1 << 31;
        const REFERENCES = 1 << 32;
        const REFERENCED_BY = 1 << 33;
        const IN_SLICE = 1 << 34;
        const SLICE_OF = 1 << 35;
    }
}

pub const fn unit_dependency_to_atom(d: UnitDependency) -> UnitDependencyAtom {
    use UnitDependency as D;
    type A = UnitDependencyAtom;

    match d {
        D::Requires => A::PULL_IN_START
            .union(A::RETROACTIVE_START_REPLACE)
            .union(A::ADD_STOP_WHEN_UNNEEDED_QUEUE)
            .union(A::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE),
        D::Requisite => A::PULL_IN_VERIFY
            .union(A::ADD_STOP_WHEN_UNNEEDED_QUEUE)
            .union(A::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE),
        D::Wants => A::PULL_IN_START_IGNORED
            .union(A::RETROACTIVE_START_FAIL)
            .union(A::ADD_STOP_WHEN_UNNEEDED_QUEUE)
            .union(A::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE),
        D::BindsTo => A::PULL_IN_START
            .union(A::RETROACTIVE_START_REPLACE)
            .union(A::CANNOT_BE_ACTIVE_WITHOUT)
            .union(A::ADD_STOP_WHEN_UNNEEDED_QUEUE)
            .union(A::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE),
        D::Upholds => A::PULL_IN_START_IGNORED
            .union(A::RETROACTIVE_START_REPLACE)
            .union(A::ADD_START_WHEN_UPHELD_QUEUE)
            .union(A::ADD_STOP_WHEN_UNNEEDED_QUEUE)
            .union(A::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE),
        D::RequiredBy => A::PROPAGATE_STOP
            .union(A::PROPAGATE_START_FAILURE)
            .union(A::PINS_STOP_WHEN_UNNEEDED)
            .union(A::DEFAULT_TARGET_DEPENDENCIES),
        D::RequisiteOf => A::PROPAGATE_STOP
            .union(A::PROPAGATE_START_FAILURE)
            .union(A::PROPAGATE_INACTIVE_START_AS_FAILURE)
            .union(A::PINS_STOP_WHEN_UNNEEDED)
            .union(A::DEFAULT_TARGET_DEPENDENCIES),
        D::WantedBy => A::DEFAULT_TARGET_DEPENDENCIES.union(A::PINS_STOP_WHEN_UNNEEDED),
        D::BoundBy => A::RETROACTIVE_STOP_ON_STOP
            .union(A::PROPAGATE_STOP)
            .union(A::PROPAGATE_START_FAILURE)
            .union(A::PINS_STOP_WHEN_UNNEEDED)
            .union(A::ADD_CANNOT_BE_ACTIVE_WITHOUT_QUEUE)
            .union(A::DEFAULT_TARGET_DEPENDENCIES),
        D::UpheldBy => A::START_STEADILY
            .union(A::DEFAULT_TARGET_DEPENDENCIES)
            .union(A::PINS_STOP_WHEN_UNNEEDED),
        D::Conflicts => A::PULL_IN_STOP.union(A::RETROACTIVE_STOP_ON_START),
        D::ConflictedBy => A::PULL_IN_STOP_IGNORED
            .union(A::RETROACTIVE_STOP_ON_START)
            .union(A::PROPAGATE_STOP_FAILURE),
        D::PropagatesStopTo => A::RETROACTIVE_STOP_ON_STOP.union(A::PROPAGATE_STOP_GRACEFUL),
        D::OnFailure => A::ON_FAILURE,
        D::OnSuccess => A::ON_SUCCESS,
        D::OnFailureOf => A::ON_FAILURE_OF,
        D::OnSuccessOf => A::ON_SUCCESS_OF,
        D::Before => A::BEFORE,
        D::After => A::AFTER,
        D::PartOf => A::ADD_DEFAULT_TARGET_DEPENDENCY_QUEUE,
        D::ConsistsOf => A::PROPAGATE_STOP,
        D::Triggers => A::TRIGGERS,
        D::TriggeredBy => A::TRIGGERED_BY,
        D::PropagatesReloadTo => A::PROPAGATES_RELOAD_TO,
        D::JoinsNamespaceOf => A::JOINS_NAMESPACE_OF,
        D::References => A::REFERENCES,
        D::ReferencedBy => A::REFERENCED_BY,
        D::InSlice => A::IN_SLICE,
        D::SliceOf => A::SLICE_OF,
        // Recorded only so that the inverse can be looked up.
        D::ReloadPropagatedFrom | D::StopPropagatedFrom => A::empty(),
    }
}
