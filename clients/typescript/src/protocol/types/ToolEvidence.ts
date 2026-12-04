// Generated from clients/protocol.schema.json by scripts/generate_clients.py.
// Do not edit: change the Rust types and regenerate.

import type {
  ToolEvidenceRecord,
} from "../../protocol.ts";

/**
 * Tool results extracted from folded history by the harness.
 */
export interface ToolEvidence {
  "omitted_results": number;
  "results": Array<ToolEvidenceRecord>;
}
