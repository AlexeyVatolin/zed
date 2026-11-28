import { connect } from "node:net";
import { isAbsolute } from "node:path";

export default function (pi) {
    const socketPath = process.env.ZED_TERMINAL_AGENT_SOCKET;
    const launch = process.env.ZED_TERMINAL_AGENT_LAUNCH;
    if (!socketPath || !launch || process.env.ZED_TERMINAL_AGENT_KIND !== "pi") return;

    function reportSession(_event, context) {
        if (context.mode !== "tui") return;

        const file = context.sessionManager.getSessionFile();
        const sessionId = file && isAbsolute(file)
            ? file
            : context.sessionManager.getSessionId();
        if (!sessionId) return;

        return new Promise((resolve) => {
            const socket = connect(socketPath);
            socket.setTimeout(1000, () => socket.destroy());
            socket.on("error", () => socket.destroy());
            socket.on("close", resolve);
            socket.on("connect", () => {
                socket.end(JSON.stringify({ event: "session", launch, session_id: sessionId }));
            });
        });
    }

    pi.on("session_start", reportSession);
    pi.on("agent_start", reportSession);
}
