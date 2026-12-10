// Generated from clients/protocol.schema.json by scripts/generate_clients.py.
// Do not edit: change the Rust types and regenerate.

import type {
  ApprovalPolicy,
  DelegationPolicy,
  Effort,
  HostContext,
  Priority,
  ToolExposure,
} from "../../protocol.ts";

/**
 * Per-agent configuration the runtime enforces.
 */
export interface AgentConfig {
  "approval"?: ApprovalPolicy;
  "build_cache"?: string | null;
  "child_preamble"?: string | null;
  "compaction_tokens"?: number | null;
  "concurrency"?: number | null;
  "cost_budget"?: number | null;
  "deadline"?: string | null;
  "delegation_policy"?: DelegationPolicy | null;
  "effort"?: Effort | null;
  "host_context"?: HostContext;
  "inherited_preamble"?: string | null;
  "instructions"?: string | null;
  "interactive"?: boolean | null;
  "leaf"?: boolean;
  "long_lived"?: boolean;
  "max_output_tokens"?: number | null;
  "max_turns"?: number | null;
  "priority"?: Priority;
  "token_budget"?: number | null;
  "tools"?: ToolExposure;
}
