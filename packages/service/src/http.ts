/**
 * HTTP-shaped values shared by the dispatcher and its sub-routers.
 *
 * `ApiResponse` is transport-neutral: the server turns it into a Response and
 * the CLI writes its body to stdout. The dispatcher maps `ApiError` to its
 * HTTP status.
 */

export interface ApiResponse {
  status: number;
  contentType: string;
  body: string;
  /** Response headers this response requires; absent means only `contentType` applies. */
  headers?: Record<string, string>;
}

export const JSON_TYPE = "application/json; charset=utf-8";
export const TEXT_TYPE = "text/plain; charset=utf-8";
export const MARKDOWN_TYPE = "text/markdown; charset=utf-8";

/** A failure that carries the HTTP status it should become. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

export function json(status: number, value: unknown, headers?: Record<string, string>): ApiResponse {
  // Trailing newline keeps CLI stdout uniform: the same body serves a terminal
  // (which reads better ending on its own line) and an HTTP client.
  return { status, contentType: JSON_TYPE, body: JSON.stringify(value) + "\n", ...(headers ? { headers } : {}) };
}

export function text(
  status: number,
  body: string,
  contentType = TEXT_TYPE,
  headers?: Record<string, string>,
): ApiResponse {
  return { status, contentType, body, ...(headers ? { headers } : {}) };
}

/**
 * Headers for a validated representation.
 *
 * `no-cache` means "revalidate before reuse", not "do not store": the copy stays
 * usable only while its validator still names the current publication, so a
 * cached topology can never outlive the basis it was built from.
 */
export function validator(etag: string): Record<string, string> {
  return { etag, "cache-control": "no-cache" };
}

/** A `304` that carries no body, only the validator that proved the copy current. */
export function notModified(etag: string): ApiResponse {
  return { status: 304, contentType: "", body: "", headers: validator(etag) };
}
