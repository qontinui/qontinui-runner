/** The `error` text of a refused runner answer, or `fallback` when it has none. */
export async function readErrorText(response: Response, fallback: string): Promise<string> {
  const body: unknown = await response.json().catch(() => null);
  if (body && typeof body === "object" && "error" in body) {
    const { error } = body;
    if (typeof error === "string" && error) return error;
  }
  return fallback;
}
