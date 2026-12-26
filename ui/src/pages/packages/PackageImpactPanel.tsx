import { useEffect, useMemo, useState } from "react";
import { Alert, Button, NumberInput, Select, StatGrid, StatusBadge, Text } from "@octofhir/ui-kit";
import type { PackageDiffReport, PackageImpactJob, PackageInfo } from "@/shared/api/types";
import {
	active,
	commonProfiles,
	createImpactMonitor,
	impactRequest,
	installedPair,
	type ImpactState,
} from "./impact";
import classes from "./PackageCompareTab.module.css";

function describeIssue({ side, code, path }: PackageImpactJob["affected"][number]["issues"][number]) {
	const element = path
		.map((part, i) => (typeof part === "number" ? `[${part}]` : `${i ? "." : ""}${part}`))
		.join("");
	return ` · ${side ? side + " " : ""}${code} ${element}`;
}

function Results({ job, type }: { job: PackageImpactJob; type: string }) {
	const { summary: s } = job;
	return (
		<>
			<StatGrid
				items={[
					{ id: "total", label: "Reviewed", value: s.total },
					{ id: "previous", label: "Previously valid", value: s.previouslyValid },
					{ id: "invalid", label: "Newly invalid", value: s.newlyInvalid, tone: "danger" },
					{ id: "valid", label: "Newly valid", value: s.newlyValid, tone: "success" },
					{ id: "stillValid", label: "Still valid", value: s.unchangedValid },
					{ id: "stillInvalid", label: "Still invalid", value: s.unchangedInvalid },
					{ id: "unresolved", label: "Unresolved", value: s.unresolved, tone: "warning" },
				]}
			/>
			{job.graphDigest && (
				<Text size="sm" c="dimmed">
					Package graph digest <code>{job.graphDigest}</code>
				</Text>
			)}
			{job.truncated && <Text size="sm">The review limit left some records unchecked.</Text>}
			{job.reportsTruncated && (
				<Text size="sm">Details are limited to 100 affected records and 10 issues per record.</Text>
			)}
			{job.affected.length > 0 && (
				<details className={classes.records}>
					<summary>Affected records ({job.affected.length})</summary>
					<ul className={classes.notes}>
						{job.affected.map((row) => (
							<li key={row.id}>
								<code>
									{type}/{row.id}
								</code>{" "}
								· {row.status === "newly_invalid" ? "Newly invalid" : "Unresolved"}
								{row.issues.map(describeIssue)}
							</li>
						))}
					</ul>
				</details>
			)}
		</>
	);
}

interface Props {
	report: PackageDiffReport;
	installed: PackageInfo[];
	current: boolean;
	onBusy: (busy: boolean) => void;
}

export function PackageImpactPanel({ report, installed, current, onBusy }: Props) {
	const [profile, setProfile] = useState<string | null>(null);
	const [limit, setLimit] = useState<number | null>(100);
	const [state, setState] = useState<ImpactState>({});
	const monitor = useMemo(
		() =>
			createImpactMonitor((next) => {
				setState(next);
				onBusy(Boolean(next.pending) || active(next.job));
			}),
		[onBusy],
	);
	useEffect(
		() => () => {
			monitor.stop();
			onBusy(false);
		},
		[monitor, onBusy],
	);

	const { job, error, pending } = state;
	const busy = Boolean(pending) || active(job);
	const profiles = commonProfiles(report);
	const selected = profiles.find((p) => p.url === profile);
	const request = impactRequest(report, installed, profile, limit);
	const bothInstalled = installedPair(report, installed);
	const hint = !current
		? "Compare the selected versions before starting a new review."
		: !bothInstalled
			? "Install both exact versions to review local records."
			: !profiles.length
				? "These versions share no eligible resource profiles."
				: null;

	return (
		<section className={classes.impact} aria-label="Background revalidation">
			<div className={classes.toolbar}>
				<strong>Review local records</strong>
				<Text size="sm" c="dimmed">
					{report.old} → {report.new}
				</Text>
				<span role="status">
					{job && (
						<StatusBadge tone={job.status === "failed" ? "danger" : "neutral"}>{job.status}</StatusBadge>
					)}
				</span>
			</div>
			<Text size="sm" c="dimmed">
				{hint ??
					"Check a limited set of local records in the background against both versions of one profile. No records or packages are changed. Requires packages.impact_enabled = true, administrator access and user/*.rs or broader wildcard permissions."}
			</Text>
			{(!hint || busy) && (
				<div className={classes.impactControls}>
					<Select
						label="Shared profile"
						placeholder="Choose a profile"
						value={profile}
						disabled={busy}
						onChange={(value) => {
							setProfile(value);
							setState({});
						}}
						data={profiles.map((p) => ({ value: p.url, label: `${p.name} · ${p.type_name}` }))}
						className={classes.name}
					/>
					<NumberInput
						label="Record limit (1–500)"
						value={limit}
						min={1}
						max={500}
						step={1}
						disabled={busy}
						onChange={(value) => {
							setLimit(value);
							setState({});
						}}
						w={146}
					/>
					{job && active(job) ? (
						<>
							<Button
								variant="outline"
								loading={pending === "cancel"}
								onClick={() => void monitor.cancel(job)}
							>
								Cancel review
							</Button>
							{error && (
								<Button variant="outline" onClick={() => void monitor.refresh(job)}>
									Refresh status
								</Button>
							)}
						</>
					) : (
						<Button
							variant="outline"
							disabled={!request || !current || busy}
							loading={pending === "start"}
							onClick={() => request && void monitor.start(request)}
						>
							Start review
						</Button>
					)}
				</div>
			)}
			{selected && (!hint || job) && (
				<Text size="sm" c="dimmed">
					{selected.url}
				</Text>
			)}
			{error && (
				<Alert color="fire" variant="light">
					{error}
				</Alert>
			)}
			{job?.status === "failed" && (
				<Alert color="fire" variant="light">
					Review failed. Check package dependencies and profile compatibility.
				</Alert>
			)}
			{job?.status === "completed" && selected && <Results job={job} type={selected.type_name} />}
		</section>
	);
}
