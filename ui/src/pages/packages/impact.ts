import { ApiResponseError, serverApi } from "@/shared/api/serverApi";
import type {
	PackageDiffReport,
	PackageImpactJob,
	PackageImpactRequest,
	PackageInfo,
} from "@/shared/api/types";

export function commonProfiles(report: PackageDiffReport) {
	return report.profiles.filter(
		(p) =>
			(p.status === "changed" || p.status === "unchanged") &&
			!p.replaces &&
			p.url.length <= 1024 &&
			/^[a-z][a-z0-9+.-]*:[^\s|#]+$/i.test(p.url) &&
			/^[A-Z][A-Za-z0-9]+$/.test(p.type_name) &&
			!["Resource", "DomainResource", "Element", "BackboneElement", "Extension"].includes(p.type_name),
	);
}

export function installedPair(report: Pick<PackageDiffReport, "old" | "new">, installed: PackageInfo[]) {
	return (
		report.old !== report.new &&
		report.old.split("@")[0] === report.new.split("@")[0] &&
		[report.old, report.new].every((id) =>
			installed.some(
				({ name, version }) =>
					`${name}@${version}` === id &&
					/^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$/.test(name) &&
					version.length <= 128 &&
					/^\d+(?:\.\d+)*(?:[-+][A-Za-z0-9.+-]+)?$/.test(version),
			),
		)
	);
}

export function impactRequest(
	report: PackageDiffReport,
	installed: PackageInfo[],
	url: string | null,
	limit: number | null,
): PackageImpactRequest | null {
	const { old, new: next } = report;
	const profile = commonProfiles(report).find((p) => p.url === url);
	if (
		!profile ||
		!limit ||
		!Number.isInteger(limit) ||
		limit < 1 ||
		limit > 500 ||
		!installedPair(report, installed)
	) {
		return null;
	}
	return { old, new: next, profile: profile.url, resourceType: profile.type_name, limit };
}

export function active(job?: PackageImpactJob) {
	return job?.status === "queued" || job?.status === "running";
}

export interface ImpactState {
	job?: PackageImpactJob;
	pending?: "start" | "cancel";
	error?: string;
}

// One monitor per comparison. Changing views drops local results and stops polling,
// without implicitly cancelling a job on the server.
export function createImpactMonitor(update: (state: ImpactState) => void) {
	let generation = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;

	function stop() {
		clearTimeout(timer);
		generation++;
	}

	async function run(
		action: { request: PackageImpactRequest } | { job: PackageImpactJob; cancel?: boolean },
	) {
		const previous = "job" in action ? action.job : undefined;
		stop();
		const ticket = generation;
		if ("request" in action) update({ pending: "start" });
		else if (action.cancel) update({ job: previous, pending: "cancel" });
		try {
			const job =
				"job" in action
					? await serverApi.packageImpactStatus(action.job.id, action.cancel ? "DELETE" : "GET")
					: await serverApi.startPackageImpact(action.request);
			if (ticket !== generation) return;
			update({ job });
			if (active(job)) timer = setTimeout(() => void run({ job }), 2000);
		} catch (error) {
			if (ticket !== generation) return;
			if (error instanceof ApiResponseError && [401, 403].includes(error.status)) {
				update({
					error:
						"Review requires packages.impact_enabled, administrator access and user/*.rs or broader wildcard permissions.",
				});
			} else if (error instanceof ApiResponseError && error.status === 409) {
				update({
					error: previous
						? "The visible records changed. Start a new review."
						: "The review queue is busy. Try again later.",
				});
			} else if (error instanceof ApiResponseError && error.status === 404 && previous) {
				update({ error: "This job is no longer available." });
			} else {
				update({
					job: previous,
					error: previous
						? "Could not confirm job status. The review may still be running."
						: "Could not confirm the review started. Check packages.impact_enabled, the installed packages and the profile.",
				});
			}
		}
	}

	return {
		start: (request: PackageImpactRequest) => run({ request }),
		refresh: (job: PackageImpactJob) => run({ job }),
		cancel: (job: PackageImpactJob) => run({ job, cancel: true }),
		stop,
	};
}
