import { componentCases } from '../component-tests.mjs';

export async function runHost(context) {
  await componentCases('agent-services', ['--lib'], 'tests::releasing_a_writable_borrow_resumes_only_its_object_waiters')(context);
  await componentCases('agent-os-activity', ['--lib'], 'tests::targeted_interrupt_removes_only_the_waiters_edges_and_allows_reregistration')(context);
}
