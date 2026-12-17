import type { Api } from "./api.js"
import { buildUrl } from "./config_.js"

type HostEventMessage =
    | { type: "ready", seq: number }
    | { type: "sessionCancelled", host_id?: number | null, seq?: number }

let redirectingToThankYou = false

export function redirectToThankYou(): void {
    if (redirectingToThankYou) {
        return
    }
    redirectingToThankYou = true

    try {
        if (document.pointerLockElement && typeof document.exitPointerLock === "function") {
            document.exitPointerLock()
        }
    } catch {
        // Never block navigation on pointer lock cleanup.
    }

    window.location.replace(buildUrl("/thank-you.html"))
}

const RECONNECT_INITIAL_MS = 500
const RECONNECT_MAX_MS = 5_000

let stopCurrentWatcher: (() => void) | null = null

/**
 * Keeps a lightweight WebSocket open to `/api/host/events` so `POST /api/host/cancel`
 * immediately redirects this tab to `/thank-you.html` regardless of UI/stream state
 * (idle, profile gate, connecting, streaming, proxy-dropped stream WS, or error overlay).
 */
export function startSessionCancelWatcher(api: Api, hostId?: number): () => void {
    stopCurrentWatcher?.()

    let stopped = false
    let ws: WebSocket | null = null
    let reconnectTimer: ReturnType<typeof setTimeout> | null = null
    let reconnectDelayMs = RECONNECT_INITIAL_MS
    let lastSeq: number | null = null

    const wsApiHost = api.host_url.replace(/^http(s)?:/, "ws$1:")

    const buildEventsUrl = (): string => {
        const params = new URLSearchParams()
        if (hostId != null && Number.isFinite(hostId)) {
            params.set("host_id", String(hostId))
        }
        if (lastSeq != null) {
            params.set("since", String(lastSeq))
        }
        const query = params.toString()
        return query ? `${wsApiHost}/host/events?${query}` : `${wsApiHost}/host/events`
    }

    const scheduleReconnect = () => {
        if (stopped || redirectingToThankYou || reconnectTimer != null) {
            return
        }
        const delay = reconnectDelayMs
        reconnectDelayMs = Math.min(RECONNECT_MAX_MS, reconnectDelayMs * 2)
        reconnectTimer = setTimeout(() => {
            reconnectTimer = null
            connect()
        }, delay)
    }

    const connect = () => {
        if (stopped || redirectingToThankYou) {
            return
        }

        let socket: WebSocket
        try {
            socket = new WebSocket(buildEventsUrl())
        } catch {
            scheduleReconnect()
            return
        }
        ws = socket

        socket.addEventListener("open", () => {
            reconnectDelayMs = RECONNECT_INITIAL_MS
        })

        socket.addEventListener("message", (event) => {
            if (typeof event.data !== "string") {
                return
            }
            let message: HostEventMessage
            try {
                message = JSON.parse(event.data) as HostEventMessage
            } catch {
                return
            }

            if (message.type === "ready" && typeof message.seq === "number") {
                lastSeq = message.seq
            } else if (message.type === "sessionCancelled") {
                stopped = true
                redirectToThankYou()
            }
        })

        socket.addEventListener("close", () => {
            if (ws === socket) {
                ws = null
            }
            scheduleReconnect()
        })

        socket.addEventListener("error", () => {
            try {
                socket.close()
            } catch {
                // Ignore close errors.
            }
        })
    }

    const stop = () => {
        if (stopped) {
            return
        }
        stopped = true
        window.removeEventListener("pagehide", stop)
        if (reconnectTimer != null) {
            clearTimeout(reconnectTimer)
            reconnectTimer = null
        }
        if (ws) {
            try {
                ws.close()
            } catch {
                // Ignore close errors.
            }
            ws = null
        }
        if (stopCurrentWatcher === stop) {
            stopCurrentWatcher = null
        }
    }

    window.addEventListener("pagehide", stop)
    stopCurrentWatcher = stop
    connect()
    return stop
}
