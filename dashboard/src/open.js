const token = location.hash.slice(1)
history.replaceState(null, "", "/open")
const response = await fetch("/session", {method: "POST", body: token})
if (response.ok) {
  const session = await response.json()
  sessionStorage.setItem("fabric.apiToken", session.token)
  location.replace("/")
} else {
  document.body.textContent = "This link is no longer valid. Restart the dashboard for a new link."
}
