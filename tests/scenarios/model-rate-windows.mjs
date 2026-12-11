import { componentCases } from '../component-tests.mjs';

export const runHost = componentCases('agent-model', ['--test', 'model_io'],
  'queue::retry_after_stops_the_whole_fifo_and_restores_the_original_order',
  'queue::requests_and_reported_tokens_each_bound_dispatch_at_their_own_rate');
