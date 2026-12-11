"""Capture local server data and publish the Workspace as FHIR Binary resources."""

import argparse
import base64
import json
from datetime import datetime, timezone
from pathlib import Path
from time import perf_counter
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen


def request(base_url, path, payload=None):
    headers = {"Accept": "application/fhir+json"}
    if payload is not None:
        headers["Content-Type"] = "application/fhir+json"
        headers["Prefer"] = "return=minimal"
    return urlopen(
        Request(
            base_url + path,
            data=json.dumps(payload).encode() if payload is not None else None,
            headers=headers,
            method="PUT" if payload is not None else "GET",
        ),
        timeout=10,
    )


def capture_probes(base_url):
    probes = {}
    for path in ("/healthz", "/fhir/metadata", "/fhir/Patient?_summary=count"):
        samples = []
        for _ in range(12):
            start = perf_counter()
            try:
                with request(base_url, path) as response:
                    response.read()
                    status = response.status
            except HTTPError as response:
                with response:
                    response.read()
                    status = response.code
            samples.append({"ms": round((perf_counter() - start) * 1000, 2), "status": status})
        probes[path] = samples
    return {"captured": datetime.now(timezone.utc).isoformat(), "probes": probes}


def capture_capabilities(base_url):
    with request(base_url, "/fhir/metadata") as response:
        statement = json.load(response)
    resources = {}
    for rest in statement.get("rest", []):
        for resource in rest.get("resource", []):
            interactions = resources.setdefault(resource["type"], set())
            interactions.update(interaction["code"] for interaction in resource.get("interaction", []))
    return {
        "version": statement["fhirVersion"],
        "resources": [
            {"type": resource, "interactions": sorted(interactions)}
            for resource, interactions in sorted(resources.items())
        ],
    }


def publish(base_url, resource_id, html):
    path = "/fhir/Binary/" + resource_id
    payload = {
        "resourceType": "Binary",
        "id": resource_id,
        "contentType": "text/html; charset=utf-8",
        "data": base64.b64encode(html.encode()).decode(),
    }
    try:
        with request(base_url, path, payload) as response:
            response.read()
    except HTTPError as response:
        with response:
            raise SystemExit(f"PUT {path} returned HTTP {response.code}: {response.read().decode()}") from response
    print(base_url + path)


def script_json(data):
    return json.dumps(data).replace("<", "\\u003c")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default="http://127.0.0.1:8100")
    parser.add_argument("--page", choices=("all", "monitor", "capabilities", "workspace"), default="all")
    args = parser.parse_args()
    base_url = args.base_url.rstrip("/")
    url = urlsplit(base_url)
    if (
        url.scheme != "http"
        or url.hostname not in ("localhost", "127.0.0.1", "::1")
        or url.username is not None
        or url.password is not None
        or url.path
        or url.query
        or url.fragment
    ):
        parser.error("--base-url must be a loopback HTTP origin")
    source = Path(__file__).resolve().parent
    if args.page in ("all", "monitor"):
        monitor = (source / "monitor.html").read_text(encoding="utf-8").replace(
            "__PROBE_DATA__", script_json(capture_probes(base_url))
        )
        publish(base_url, "workspace-monitor", monitor)
    if args.page in ("all", "capabilities"):
        capabilities = (source / "capabilities.html").read_text(encoding="utf-8").replace(
            "__CAPABILITY_DATA__", script_json(capture_capabilities(base_url))
        )
        publish(base_url, "workspace-capabilities", capabilities)
    if args.page in ("all", "workspace"):
        publish(base_url, "workspace", (source / "workspace.html").read_text(encoding="utf-8"))


if __name__ == "__main__":
    main()
