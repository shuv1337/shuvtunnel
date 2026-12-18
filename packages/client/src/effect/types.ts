import type { Effect, Scope, Stream } from "effect";
import type { ShuvTunnelError } from "./errors.js";

export interface ShuvTunnelProfileOptions {
  readonly profile?: string;
}

export type ShuvTunnelProvisionStage =
  /** `ensure` found a stored tunnel and is checking its certificate with the server. */
  | "checking-certificate"
  | "creating-tunnel"
  | "generating-key"
  | "generating-csr"
  | "resuming-certificate"
  | "requesting-certificate"
  | "waiting-certificate"
  | "saving-identity"
  | "ready";

/** PROXY protocol version a route sends to its target before any payload. */
export type ShuvTunnelProxyProtocol = "v1" | "v2";

/** A route target with options. */
export interface ShuvTunnelRoute {
  /** `host:port` of the local service. */
  readonly target: string;
  /**
   * Writes a PROXY protocol header carrying the visitor's address to the
   * target before each connection's data. Only enable it for targets that
   * expect one.
   */
  readonly proxyProtocol?: ShuvTunnelProxyProtocol;
}

/**
 * Route name (`@` for the tunnel hostname, or a subdomain label) to its
 * `host:port` target, or to a target with options.
 */
export type ShuvTunnelRoutes = Readonly<Record<string, string | ShuvTunnelRoute>>;

/** Called with each step of creating a tunnel or getting its certificate. */
export interface ShuvTunnelProgressOptions {
  readonly onProgress?: (stage: ShuvTunnelProvisionStage) => void;
}

/** Public URL of each route: `https://<route>.<hostname>`, or `https://<hostname>` for `@`. */
export type ShuvTunnelUrls = Readonly<Record<string, string>>;

export interface ShuvTunnelIdentity {
  readonly id: string;
  readonly hostname: string;
  readonly token: string;
  readonly privateKey: string;
  readonly certificate: string;
  readonly chain: string;
  readonly certificateExpiry: Date;
}

export interface ShuvTunnelPendingIdentity {
  readonly id: string;
  readonly hostname: string;
  readonly token: string;
  readonly privateKey: string;
  readonly csr: string;
}

export interface ShuvTunnelStoredTunnel {
  readonly profile: string;
  readonly tunnel: ShuvTunnelIdentity;
}

export type ShuvTunnelClientEvent =
  | { readonly type: "connecting"; readonly attempt: number }
  | { readonly type: "connected"; readonly session: string; readonly routes: ReadonlyArray<string> }
  | { readonly type: "disconnected"; readonly reason: string }
  | { readonly type: "reconnecting"; readonly attempt: number; readonly delayMs: number }
  /**
   * Another bridge holds a route (`attach_error` `route_conflict`). `routes`
   * are the ones this attach claimed: the server does not say which is held.
   */
  | { readonly type: "route-conflict"; readonly routes: ReadonlyArray<string> }
  | { readonly type: "connection-opened"; readonly conn: number; readonly route: string; readonly peer: string }
  | { readonly type: "connection-closed"; readonly conn: number; readonly route: string; readonly error?: string }
  | { readonly type: "certificate-renewed"; readonly expiry: string }
  | { readonly type: "stopped"; readonly error?: string };

export interface ShuvTunnelStatus {
  readonly state: "waiting-routes" | "connecting" | "connected" | "reconnecting" | "stopped";
  readonly hostname: string;
  readonly routes: ShuvTunnelRoutes;
  readonly session?: string;
  readonly connections: number;
  readonly lastError?: string;
  /** Unix milliseconds of the last successful attach. */
  readonly connectedAt?: number;
}

export interface ShuvTunnelConnectOptions extends ShuvTunnelProfileOptions {
  readonly routes: ShuvTunnelRoutes;
  /**
   * What to do when another bridge holds a route. `"retry"` (the default)
   * retries with backoff, taking the route over once the other bridge goes
   * away. `"fail"` stops the tunnel: `connect` fails with code
   * `route_conflict`, or `closed` does if the conflict happens on a later
   * attach. Both emit `route-conflict` first.
   */
  readonly onRouteConflict?: "retry" | "fail";
  /**
   * Called with every event as it happens, including those before `connect`
   * completes (such as `route-conflict` while it retries), which `events`
   * cannot deliver yet.
   */
  readonly onEvent?: (event: ShuvTunnelClientEvent) => void;
}

export interface ShuvTunnelConnection {
  readonly tunnel: ShuvTunnelIdentity;
  readonly events: Stream.Stream<ShuvTunnelClientEvent>;
  readonly status: Effect.Effect<ShuvTunnelStatus>;
  /** The public URL of each current route; follows `setRoutes`. */
  readonly urls: Effect.Effect<ShuvTunnelUrls>;
  readonly setRoutes: (routes: ShuvTunnelRoutes) => Effect.Effect<void, ShuvTunnelError>;
  /** Completes when the tunnel stops after a fatal error or is closed. */
  readonly closed: Effect.Effect<void, ShuvTunnelError>;
  readonly close: Effect.Effect<void>;
}

export interface ShuvTunnelEffectClient {
  readonly profile: {
    readonly list: () => Effect.Effect<ReadonlyArray<string>, ShuvTunnelError>;
  };
  readonly tunnel: {
    readonly list: () => Effect.Effect<ReadonlyArray<ShuvTunnelStoredTunnel>, ShuvTunnelError>;
    readonly get: (
      options?: ShuvTunnelProfileOptions,
    ) => Effect.Effect<ShuvTunnelIdentity | undefined, ShuvTunnelError>;
    readonly pending: (
      options?: ShuvTunnelProfileOptions,
    ) => Effect.Effect<Pick<ShuvTunnelPendingIdentity, "id" | "hostname"> | undefined, ShuvTunnelError>;
    readonly resume: (
      options?: ShuvTunnelProfileOptions & {
        readonly onProgress?: (stage: ShuvTunnelProvisionStage) => void;
      },
    ) => Effect.Effect<ShuvTunnelIdentity | undefined, ShuvTunnelError>;
    readonly create: (
      options?: ShuvTunnelProfileOptions & {
        readonly onProgress?: (stage: ShuvTunnelProvisionStage) => void;
      },
    ) => Effect.Effect<ShuvTunnelIdentity, ShuvTunnelError>;
    readonly ensure: (
      options?: ShuvTunnelProfileOptions & ShuvTunnelProgressOptions,
    ) => Effect.Effect<ShuvTunnelIdentity, ShuvTunnelError>;
    readonly remove: (
      options?: ShuvTunnelProfileOptions,
    ) => Effect.Effect<void, ShuvTunnelError>;
    /**
     * Starts forwarding routes for the profile's tunnel, creating it if
     * needed. Succeeds once the bridge first attaches and keeps reconnecting
     * until the scope closes. Interrupting it while it attaches stops the
     * tunnel and any certificate work it started.
     */
    readonly connect: (
      options: ShuvTunnelConnectOptions,
    ) => Effect.Effect<ShuvTunnelConnection, ShuvTunnelError, Scope.Scope>;
  };
}
