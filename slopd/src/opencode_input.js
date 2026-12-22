import { Plugin } from "@opencode/plugin/tui"
import { execFile } from "node:child_process"

export default Plugin.define({
  id: "slopd.opencode.input",
  setup(ctx) {
    const pane = process.env.TMUX_PANE
    const socket = process.env.TMUX?.split(",").slice(0, -2).join(",")
    if (!socket || !pane) return

    // Session selection can precede mounting the prompt and its key bindings.
    function check() {
      const route = ctx.ui.router.current()
      if (route.type !== "session" || route.sessionID !== ctx.options.sessionID) return
      if (!ctx.renderer.currentFocusedEditor?.focused) return
      if (!ctx.keymap.commands().some(command => command.id === "prompt.submit")) return

      cleanup()
      execFile("tmux", ["-S", socket, "set-option", "-p", "-t", pane, ctx.options.readyOption, "ready"], error => {
        if (error) console.error("slopd: could not report OpenCode input readiness", error)
      })
    }

    function cleanup() {
      ctx.renderer.off("focused_editor", check)
    }

    ctx.renderer.on("focused_editor", check)
    check()
    return cleanup
  },
})
