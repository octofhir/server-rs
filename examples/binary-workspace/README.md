# Binary Workspace

Run the publisher against a local OctoFHIR development instance with Binary read and write access.

```sh
python3 examples/binary-workspace/publish.py --base-url http://127.0.0.1:8100
```

Open [Performance](http://127.0.0.1:8100/fhir/Binary/workspace#app=monitor) or
[FHIR capabilities](http://127.0.0.1:8100/fhir/Binary/workspace#app=capabilities). The Workspace reads the
fragment in the browser and loads the selected Binary page.

- **Performance** displays captured response times from local requests to health, metadata, and a FHIR count query.
- **FHIR capabilities** filters the resource types and interactions advertised by the local CapabilityStatement.

The publisher captures and embeds fresh data on each run. Pass `--page monitor` to update only the
Performance dashboard. Each page has a stable resource ID. To
publish a dashboard independently, encode its HTML as base64 in `Binary.data`, set
`contentType` to `text/html; charset=utf-8`, and send the FHIR JSON to
`PUT /fhir/Binary/{id}`. Edit the Workspace's navigation when adding a new page.
In-browser scripts run in a sandbox. Gather API data in the publisher and embed the fields the
dashboard displays. Use this example with synthetic and local diagnostic data.

Inspect the page or its FHIR representation by choosing an Accept media type.

```sh
curl -fsS -H 'Accept: text/html' http://127.0.0.1:8100/fhir/Binary/workspace-monitor
curl -fsS -H 'Accept: application/fhir+json' http://127.0.0.1:8100/fhir/Binary/workspace-monitor
```
