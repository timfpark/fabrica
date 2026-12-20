import createClient from "openapi-fetch";
import type { Client, ClientOptions } from "openapi-fetch";
import type { components, paths } from "./generated/schema";

export type { components, paths };
export type TelemetryApiClient = Client<paths>;

const dynamicGlobalFetch: NonNullable<ClientOptions["fetch"]> = (input) =>
  globalThis.fetch(input);

function resolveSameOriginBaseUrl(): string {
  if (
    typeof window !== "undefined" &&
    window.location.origin !== "null" &&
    window.location.origin.length > 0
  ) {
    return window.location.origin;
  }
  return "http://127.0.0.1:5180";
}

export function createTelemetryApiClient(
  options: ClientOptions = {},
): TelemetryApiClient {
  return createClient<paths>({
    baseUrl: resolveSameOriginBaseUrl(),
    fetch: dynamicGlobalFetch,
    ...options,
  });
}

export const apiClient: TelemetryApiClient = createTelemetryApiClient();
