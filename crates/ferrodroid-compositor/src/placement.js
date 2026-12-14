// targetPid, receiver and saved are supplied by the owning compositor.
function attach(w) {
    if (w.pid !== targetPid || !w.normalWindow) return;
    workspace.windowAdded.disconnect(attach);
    const area = output => workspace.clientArea(KWin.MaximizeArea, output, workspace.currentDesktop);
    if (saved) {
        const output = workspace.screens.find(s => s.name === saved.output) || w.output;
        const a = area(output);
        const width = Math.min(a.width, saved.width);
        const height = Math.min(a.height, saved.height);
        // Offsets are relative to the output, including after monitor rearrangement.
        w.frameGeometry = {
            x: Math.max(a.x, Math.min(a.x + saved.x, a.x + a.width - width)),
            y: Math.max(a.y, Math.min(a.y + saved.y, a.y + a.height - height)),
            width, height
        };
    }
    function remember() {
        if (!w.output || w.minimized || w.fullScreen) return;
        const a = area(w.output);
        const g = w.frameGeometry;
        callDBus(receiver, "/Window", "org.ferrodroid.Window", "Moved", JSON.stringify({
            output: w.output.name, x: Math.round(g.x - a.x), y: Math.round(g.y - a.y),
            width: Math.round(g.width), height: Math.round(g.height)
        }));
    }
    w.frameGeometryChanged.connect(remember);
    remember();
}

workspace.windowAdded.connect(attach);
for (const w of workspace.windowList()) attach(w);
