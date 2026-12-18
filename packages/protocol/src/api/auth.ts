import { Context } from "effect";
import { HttpApiMiddleware, HttpApiSecurity } from "effect/http-api";
import { Tunnel } from "../tunnel.js";
import { UnauthorizedError } from "./errors.js";

export class ShuvTunnelAuthorizationToken extends Context.Service<
  ShuvTunnelAuthorizationToken,
  Tunnel.Token
>()("@shuvtunnel/protocol/ShuvTunnelAuthorizationToken") {}

export class ShuvTunnelAuthorization extends HttpApiMiddleware.Service<
  ShuvTunnelAuthorization,
  { provides: ShuvTunnelAuthorizationToken }
>()("@shuvtunnel/protocol/ShuvTunnelAuthorization", {
  security: { bearer: HttpApiSecurity.bearer },
  error: UnauthorizedError,
}) {}
