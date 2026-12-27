import { EmptyState, Skeleton } from "@octofhir/ui-kit";
import { memo, useEffect, useRef } from "react";

import { CircleAlert as CircleExclamation, Activity as Pulse } from "lucide-react";
import type { LogEntry as LogEntryType } from "@/shared/api/types";
import { LogEntry } from "./LogEntry";
import classes from "./LogStream.module.css";

interface LogStreamProps {
	logs: LogEntryType[];
	isConnected: boolean;
	isPaused: boolean;
	connectionError: string | null;
	autoScroll?: boolean;
}

function ConnectingSkeleton() {
	return (
		<output className={classes.skeletonList} aria-busy="true" aria-label="Connecting to log stream">
			{Array.from({ length: 8 }).map((_, i) => (
				// biome-ignore lint/suspicious/noArrayIndexKey: static placeholder rows
				<div key={i} className={classes.skeletonRow}>
					<Skeleton className={classes.skeletonTimestamp} />
					<Skeleton className={classes.skeletonBadge} />
					<Skeleton className={classes.skeletonMessage} />
				</div>
			))}
		</output>
	);
}

function LogStreamComponent({
	logs,
	isConnected,
	isPaused,
	connectionError,
	autoScroll = true,
}: LogStreamProps) {
	const bottomRef = useRef<HTMLDivElement>(null);
	const userScrolledRef = useRef(false);
	// Once the ring is full, the latest ID changes while the length stays fixed.
	const latestId = logs.at(-1)?.id;
	useEffect(() => {
		if (latestId === undefined) userScrolledRef.current = false;
		if (autoScroll && !isPaused && !userScrolledRef.current) {
			bottomRef.current?.scrollIntoView({ block: "end" });
		}
	}, [latestId, autoScroll, isPaused]);

	if (connectionError) {
		return (
			<div className={classes.emptyState}>
				<EmptyState
					image={<CircleExclamation width={48} height={48} className={classes.errorIcon} aria-hidden="true" />}
					title="Connection error"
					description={connectionError}
				/>
			</div>
		);
	}

	if (!isConnected) {
		return (
			<div className={classes.container}>
				<ConnectingSkeleton />
			</div>
		);
	}

	if (logs.length === 0) {
		return (
			<div className={classes.emptyState}>
				<EmptyState
					image={<Pulse width={48} height={48} className={classes.emptyIcon} aria-hidden="true" />}
					title={isPaused ? "Stream paused" : "No logs yet"}
					description={
						isPaused
							? "The stream is paused. Resume to see new log events."
							: "Waiting for log events. Logs will appear here as they are generated."
					}
				/>
			</div>
		);
	}

	return (
		<div
			className={classes.container}
			onScroll={(event) => {
				const { scrollTop, scrollHeight, clientHeight } = event.currentTarget;
				userScrolledRef.current = scrollHeight - scrollTop - clientHeight >= 50;
			}}
		>
			<div className={classes.logList}>
				{logs.map((log) => (
					<LogEntry key={log.id} entry={log} />
				))}
				<div ref={bottomRef} className={classes.bottomAnchor} />
			</div>
		</div>
	);
}

export const LogStream = memo(LogStreamComponent);
