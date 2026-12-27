import type { LogEntry } from "@/shared/api/types";

// One bounded history for live and paused streams. React keeps the last published
// snapshot while paused. Ingesting a burst never copies the history per message.
export function createLogBuffer(limit: number, publish: (logs: LogEntry[]) => void) {
	const capacity = Number.isFinite(limit) ? Math.max(0, Math.floor(limit)) : 1000;
	const entries: LogEntry[] = [];
	let next = 0;
	let paused = false;
	let frame: number | undefined;

	function cancel() {
		if (frame !== undefined) cancelAnimationFrame(frame);
		frame = undefined;
	}

	function flush() {
		frame = undefined;
		publish(next === 0 ? entries.slice() : entries.slice(next).concat(entries.slice(0, next)));
	}

	function reset() {
		cancel();
		entries.length = 0;
		next = 0;
	}

	return {
		append(entry: LogEntry) {
			if (!capacity) return;
			if (entries.length < capacity) {
				entries.push(entry);
			} else {
				entries[next] = entry;
				next = (next + 1) % capacity;
			}
			if (!paused && frame === undefined) frame = requestAnimationFrame(flush);
		},
		pause() {
			paused = true;
			cancel();
		},
		resume() {
			if (!paused) return;
			paused = false;
			flush();
		},
		clear() {
			reset();
			publish([]);
		},
		reset,
	};
}
