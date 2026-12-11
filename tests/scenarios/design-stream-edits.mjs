import { componentCases } from '../component-tests.mjs';

export const runHost = componentCases(
    'stream', ['--lib'],
    'edges::tests::edits_see_fifo_projection_and_only_become_visible_at_boundary',
    'edges::tests::rejected_insertion_or_unknown_target_leaves_both_edges_intact',
    'tests::identity_covers_exact_input_bytes',
    'tests::source_order_numbers_and_proof_obligations',
    'tests::calls_check_binding_kind_and_type_sequences',
    'native_tests::real_integer_templates_and_frame_spills',
    'native_tests::unaligned_vectors_scalar_floats_and_atomic_templates',
    'native_tests::dynamic_bounds_and_alignment_stop_before_any_write',
    'native_tests::cached_code_survives_rebinding_and_checks_constants_only_on_use',
    'native_tests::checkpoints_use_only_taken_edges_and_resume_at_the_decided_target',
);
