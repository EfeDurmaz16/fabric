export type Look = "light" | "dark"

const key = "fabric.look"

const system = () =>
  matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light"

export function currentLook(): Look {
  const saved = localStorage.getItem(key)
  return saved === "light" || saved === "dark" ? saved : system()
}

/// A choice that equals the system's is dropped, so the page follows it again.
export function chooseLook(look: Look) {
  if (look === system()) localStorage.removeItem(key)
  else localStorage.setItem(key, look)
  applyLook()
}

export function applyLook() {
  document.documentElement.dataset.look = currentLook()
}
