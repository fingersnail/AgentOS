import { componentCases } from '../component-tests.mjs';

export const runHost = componentCases('agent-net', ['--lib'],
  'client::pool_tests::each_owner_keeps_its_own_idle_limit_and_expires_only_its_sockets');
