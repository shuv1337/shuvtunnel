import { Schema } from "effect";

export class ShuvTunnelClientError extends Schema.TaggedError<ShuvTunnelClientError>()(
  "ShuvTunnelClientError",
  {
    message: Schema.String,
    /** The bridge's `attach_error` code when attaching failed, such as `bad_token` or `route_conflict`. */
    code: Schema.optional(Schema.String),
    cause: Schema.optional(Schema.Defect()),
  },
) {}

export class ShuvTunnelStorageError extends Schema.TaggedError<ShuvTunnelStorageError>()(
  "ShuvTunnelStorageError",
  { message: Schema.String, cause: Schema.optional(Schema.Defect()) },
) {}

export type ShuvTunnelError = ShuvTunnelClientError | ShuvTunnelStorageError;
