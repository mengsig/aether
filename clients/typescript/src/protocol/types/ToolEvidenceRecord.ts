// Generated from clients/protocol.schema.json by scripts/generate_clients.py.
// Do not edit: change the Rust types and regenerate.

import type {
  ArtifactId,
} from "../../protocol.ts";

/**
 * Bounded excerpts and retrieval metadata for one recorded tool result.
 */
export interface ToolEvidenceRecord {
  "arguments_preview"?: string | null;
  "artifact"?: ArtifactId | null;
  "block_index": number;
  "exit_code"?: number | null;
  "is_error": boolean;
  "key_lines": Array<string>;
  "output_log"?: string | null;
  "result_seq": number;
  "tool"?: string | null;
}
