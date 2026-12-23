/**
 * Whether `reason` is the client's sentence for a peer on another version of
 * the mount protocol (`agent_share_mount::OTHER_VERSION`). A test pins the
 * marker to the Rust text.
 */
export function isVersionMismatch(reason: string): boolean {
  return reason.includes('made by a different version of agent-share')
}
