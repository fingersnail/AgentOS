import { componentCases } from '../component-tests.mjs';

export const runHost = componentCases(
    'stream', ['--lib'],
    'runtime_tests::subscribed_agent_extends_open_edge_and_repairs_the_faulting_instruction',
    'runtime_tests::missing_interface_switches_environment_and_agent_reply_resumes_once',
    'runtime_tests::nested_region_miss_names_the_callee_flow_environment_and_frame',
    'runtime_tests::trial_native_writes_remain_private_and_discard_reopens_refs_in_shared_environments',
);
