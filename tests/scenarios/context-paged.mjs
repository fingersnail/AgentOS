import { componentCases } from '../component-tests.mjs';

export const runHost = componentCases('context', ['--lib'],
  'tests::paged_history_preserves_output_offsets_and_reads_only_descriptor_pages_for_views');
