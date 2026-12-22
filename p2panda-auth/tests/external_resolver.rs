// SPDX-License-Identifier: MIT OR Apache-2.0

//! A `Resolver` implemented outside the crate, rebuilding group states with `apply_action`.

use std::collections::HashSet;

use p2panda_auth::Access;
use p2panda_auth::group::{
    GroupCrdt, GroupCrdtInnerError, GroupCrdtInnerState, GroupMember, apply_action,
};
use p2panda_auth::test_utils::{
    Conditions, MemberId, MessageId, TestGroup, TestGroupState, TestOperation, add_member,
    create_group, promote_member, remove_member,
};
use p2panda_auth::traits::{Operation, Resolver};
use petgraph::algo::toposort;

const G1: char = '1';

const ALICE: char = 'A';
const BOB: char = 'B';
const CLAIRE: char = 'C';

/// Rebuilds every state on each operation and filters nothing.
struct ApplyAll;

impl Resolver<MemberId, MessageId, TestOperation, Conditions> for ApplyAll {
    type State = GroupCrdtInnerState<MemberId, MessageId, TestOperation, Conditions>;
    type Error = GroupCrdtInnerError<MessageId>;

    fn rebuild_required(_y: &Self::State, _operation: &TestOperation) -> Result<bool, Self::Error> {
        Ok(true)
    }

    fn process(mut y: Self::State) -> Result<Self::State, Self::Error> {
        for id in toposort(&y.graph, None).expect("graph has no cycle") {
            let operation = y.operations[&id].clone();
            let dependencies = HashSet::from_iter(operation.dependencies());
            let groups_y = apply_action(
                y.state_at(&dependencies)?,
                operation.group_id(),
                id,
                operation.author(),
                &operation.action(),
                &y.ignore,
            )
            .state()
            .to_owned();
            y.states.insert(id, groups_y);
        }
        Ok(y)
    }
}

type ExternalGroup = GroupCrdt<MemberId, MessageId, TestOperation, Conditions, ApplyAll>;

fn sorted_members(
    mut members: Vec<(MemberId, Access<Conditions>)>,
) -> Vec<(MemberId, Access<Conditions>)> {
    members.sort();
    members
}

#[test]
fn external_resolver_matches_strong_remove() {
    let op0 = create_group(
        ALICE,
        0,
        G1,
        vec![
            (GroupMember::Individual(ALICE), Access::manage()),
            (GroupMember::Individual(BOB), Access::read()),
        ],
        vec![],
    );
    let op1 = add_member(
        ALICE,
        1,
        G1,
        GroupMember::Individual(CLAIRE),
        Access::write(),
        vec![op0.id()],
    );
    let op2 = promote_member(
        ALICE,
        2,
        G1,
        GroupMember::Individual(BOB),
        Access::manage(),
        vec![op1.id()],
    );
    let op3 = remove_member(BOB, 3, G1, GroupMember::Individual(CLAIRE), vec![op2.id()]);

    let mut external = ExternalGroup::init();
    let mut strong = TestGroupState::new();
    for op in [op0, op1, op2, op3] {
        external = ExternalGroup::process(external, &op).unwrap();
        strong = TestGroup::process(strong, &op).unwrap();
        assert_eq!(
            sorted_members(external.members(G1)),
            sorted_members(strong.members(G1)),
        );
    }

    assert_eq!(
        sorted_members(external.members(G1)),
        vec![(ALICE, Access::manage()), (BOB, Access::manage())],
    );
}
