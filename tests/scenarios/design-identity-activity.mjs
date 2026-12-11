import { componentCases } from '../component-tests.mjs';

const contracts = componentCases(
    'iface-acceptance', ['--manifest-path', 'tests/iface-acceptance/Cargo.toml', '--test', 'contracts'],
    'object_identity_versions_changes_and_cascade',
    'event_index_wakes_only_matching_agents',
    'repeated_changes_wake_once',
    'inbox_retains_last_three_in_source_order',
    'activity_wait_releases_dispatch_and_preserves_resume_state',
    'activity_cancellation_reaches_grandchildren_and_preserves_unrelated_work',
    'context_fork_preserves_a_shared_stable_prefix_and_private_tail',
    'environment_publishes_fills_and_rebinds_to_direct_readers',
    'missing_region_retries_the_suspended_access',
    'missing_region_can_be_created_after_the_fault_and_read_on_retry',
    'trial_writes_isolate_and_normal_forks_share',
    'bound_device_receives_its_object_and_caller_and_returns_the_driver_result',
);

const lifecycle = componentCases('agent-services', ['--lib'],
    'tests::fork_inherits_context_and_bindings_and_cascades_only_private_resources');

export async function runHost(context) {
    await contracts(context);
    await lifecycle(context);
}
