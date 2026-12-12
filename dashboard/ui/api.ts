export async function api<T>(path: string, body?: unknown): Promise<T> {
  const token = sessionStorage.getItem("fabric.apiToken")
  if (!token)
    throw new Error(
      "Use the browser tab opened with the private dashboard link.",
    )
  const response = await fetch(path, {
    method: body === undefined ? "GET" : "POST",
    headers: {
      "X-Fabric-Token": token,
      ...(body === undefined
        ? {}
        : { "Content-Type": "application/json", "X-Fabric-Action": "1" }),
    },
    body: JSON.stringify(body),
  })
  const result = await response.json().catch(() => null)
  if (!response.ok || !result)
    throw new Error(
      result?.error || "Could not reach Fabric. Check the dashboard process.",
    )
  return result
}
