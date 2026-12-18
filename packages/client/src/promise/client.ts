import { Effect, Exit, ManagedRuntime, Scope, Stream } from "effect";
import {
  ShuvTunnelClient,
  type ShuvTunnelClientOptions as EffectClientOptions,
} from "../effect/client.js";
import type {
  ShuvTunnelClientEvent,
  ShuvTunnelConnectOptions,
  ShuvTunnelIdentity,
  ShuvTunnelPendingIdentity,
  ShuvTunnelProfileOptions,
  ShuvTunnelProgressOptions,
  ShuvTunnelProvisionStage,
  ShuvTunnelRoutes,
  ShuvTunnelStatus,
  ShuvTunnelStoredTunnel,
  ShuvTunnelUrls,
} from "../effect/types.js";
import { toEffectStorage, type ShuvTunnelStorage } from "./storage.js";

export interface ShuvTunnelClientOptions {
  /** The API to use; defaults to `SHUVTUNNEL_API`, then `https://shuv.zip`. */
  readonly api?: URL | string;
  readonly store?: ShuvTunnelStorage;
  /**
   * An `http://` or `https://` proxy URL (credentials as userinfo) for the API
   * and the bridge, instead of the one `HTTPS_PROXY`, `HTTP_PROXY`,
   * `ALL_PROXY` and `NO_PROXY` select. On Node it needs the `undici` package.
   * `create` throws a `ShuvTunnelClientError` when the proxy cannot be used.
   */
  readonly proxy?: string;
}

export interface ShuvTunnelConnection {
  readonly tunnel: ShuvTunnelIdentity;
  readonly events: AsyncIterable<ShuvTunnelClientEvent>;
  readonly status: () => ShuvTunnelStatus;
  /**
   * The public URL of each current route, such as
   * `{ api: "https://api.<hostname>", "@": "https://<hostname>" }`. Follows `setRoutes`.
   */
  readonly urls: ShuvTunnelUrls;
  /**
   * Replaces the routes. Changing only targets applies immediately; adding or
   * removing names re-attaches the bridge.
   */
  readonly setRoutes: (routes: ShuvTunnelRoutes) => Promise<void>;
  /** Settles when the tunnel stops after a fatal error or is closed. */
  readonly closed: Promise<void>;
  readonly close: () => Promise<void>;
}

export interface ShuvTunnelPromiseClient {
  readonly profile: {
    readonly list: () => Promise<ReadonlyArray<string>>;
  };
  readonly tunnel: {
    readonly list: () => Promise<ReadonlyArray<ShuvTunnelStoredTunnel>>;
    readonly get: (options?: ShuvTunnelProfileOptions) => Promise<ShuvTunnelIdentity | undefined>;
    readonly pending: (
      options?: ShuvTunnelProfileOptions,
    ) => Promise<Pick<ShuvTunnelPendingIdentity, "id" | "hostname"> | undefined>;
    readonly resume: (
      options?: ShuvTunnelProfileOptions & {
        readonly onProgress?: (stage: ShuvTunnelProvisionStage) => void;
      },
    ) => Promise<ShuvTunnelIdentity | undefined>;
    readonly create: (
      options?: ShuvTunnelProfileOptions & {
        readonly onProgress?: (stage: ShuvTunnelProvisionStage) => void;
      },
    ) => Promise<ShuvTunnelIdentity>;
    readonly ensure: (
      options?: ShuvTunnelProfileOptions & ShuvTunnelProgressOptions,
    ) => Promise<ShuvTunnelIdentity>;
    readonly remove: (options?: ShuvTunnelProfileOptions) => Promise<void>;
    /**
     * Starts forwarding routes for the profile's tunnel, creating it if
     * needed. Resolves once the bridge first attaches; reconnects until closed.
     * Aborting `signal` while it attaches rejects with the signal's reason and
     * stops the attach and any certificate work; aborting later closes the
     * connection.
     */
    readonly connect: (
      options: ShuvTunnelConnectOptions & { readonly signal?: AbortSignal },
    ) => Promise<ShuvTunnelConnection>;
  };
  readonly dispose: () => Promise<void>;
}

export function create(options: ShuvTunnelClientOptions = {}): ShuvTunnelPromiseClient {
  const effectOptions: EffectClientOptions = {
    api: options.api,
    ...(options.proxy === undefined ? {} : { proxy: options.proxy }),
    ...(options.store ? { storage: toEffectStorage(options.store) } : {}),
  };
  const runtime = ManagedRuntime.make(ShuvTunnelClient.layer(effectOptions));
  const withClient = <A, E>(
    f: (client: ShuvTunnelClient["Service"]) => Effect.Effect<A, E>,
  ) => runtime.runPromise(Effect.flatMap(ShuvTunnelClient, f));

  return {
    profile: { list: () => withClient((client) => client.profile.list()) },
    tunnel: {
      list: () => withClient((client) => client.tunnel.list()),
      get: (input) => withClient((client) => client.tunnel.get(input)),
      pending: (input) => withClient((client) => client.tunnel.pending(input)),
      resume: (input) => withClient((client) => client.tunnel.resume(input)),
      create: (input) => withClient((client) => client.tunnel.create(input)),
      ensure: (input) => withClient((client) => client.tunnel.ensure(input)),
      remove: (input) => withClient((client) => client.tunnel.remove(input)),
      connect: async (input) => {
        const signal = input.signal;
        signal?.throwIfAborted();
        const scope = await runtime.runPromise(Scope.make());
        const closeScope = () => runtime.runPromise(Scope.close(scope, Exit.void));
        const connection = await runtime
          .runPromise(
            Effect.flatMap(ShuvTunnelClient, (client) => client.tunnel.connect(input)).pipe(
              Effect.provideService(Scope.Scope, scope),
            ),
            signal ? { signal } : undefined,
          )
          .catch(async (error) => {
            await closeScope();
            if (signal?.aborted) throw signal.reason;
            throw error;
          });
        const close = () => runtime.runPromise(connection.close).finally(closeScope);
        if (signal?.aborted) {
          await close();
          throw signal.reason;
        }
        signal?.addEventListener("abort", () => void close(), { once: true });
        return {
          tunnel: connection.tunnel,
          events: Stream.toAsyncIterable(connection.events),
          status: () => runtime.runSync(connection.status),
          get urls() {
            return runtime.runSync(connection.urls);
          },
          setRoutes: (routes) => runtime.runPromise(connection.setRoutes(routes)),
          closed: runtime.runPromise(connection.closed).finally(closeScope),
          close,
        };
      },
    },
    dispose: () => runtime.dispose(),
  };
}
