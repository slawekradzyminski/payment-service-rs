"""Sends the same requests to the Java (17004) and the Rust (17005) payment-service and diffs
what a consumer observes: status, the headers that carry meaning, the JSON body (ids and
timestamps replaced by placeholders numbered in order of appearance) and, at the end, the rows
each service wrote. Run through scripts/parity-check.sh, which starts both and exports tokens.

Exit status 0 when every comparison matches except the documented differences in ALLOWED."""

import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

SERVICES = {"java": "http://127.0.0.1:17004", "rust": "http://127.0.0.1:17005"}
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
LOCAL_TS = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2}(\.\d+)?)?Z?")
HEADERS = ["content-type", "idempotent-replayed", "allow", "accept", "x-content-type-options",
           "x-frame-options", "cache-control", "x-xss-protection"]
T = {k: v for k, v in os.environ.items() if k.startswith("TOKEN_")}

# name -> why the answers may differ (recorded in PORTING.md)
ALLOWED = {
    "blank card number": "both @NotBlank and @Pattern fail on card.number; Hibernate Validator reports "
                         "them in hash order, so Java answers either message (seen both); Rust always "
                         "answers 'Card number is required'",
    "token without exp": "jjwt accepts a token without exp (200); the Rust service requires exp and "
                         "answers 401, since both backends always issue it",
}

failures = []
results = []


class Normalizer:
    """Replaces UUIDs with <uuid-N> per service, in order of first appearance."""

    def __init__(self):
        self.ids = {}

    def text(self, value):
        def uuid(match):
            return self.ids.setdefault(match.group(0), f"<uuid-{len(self.ids) + 1}>")
        value = UUID.sub(uuid, value)
        return LOCAL_TS.sub("<ts>", value)

    def json(self, value):
        if isinstance(value, dict):
            return {k: self.json(v) for k, v in value.items()}
        if isinstance(value, list):
            return [self.json(v) for v in value]
        if isinstance(value, str):
            return self.text(value)
        return value


NORMALIZERS = {name: Normalizer() for name in SERVICES}


def call(service, method, path, token=None, body=None, headers=None, raw=None):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    request = urllib.request.Request(SERVICES[service] + path, data=data, method=method)
    if token:
        request.add_header("Authorization", "Bearer " + token)
    if body is not None:
        request.add_header("Content-Type", "application/json")
    for name, value in (headers or {}).items():
        request.add_header(name, value)
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            return response.status, response.headers, response.read().decode()
    except urllib.error.HTTPError as error:
        return error.code, error.headers, error.read().decode()


def observed(service, response, keep_request_id):
    status, headers, text = response
    norm = NORMALIZERS[service]
    try:
        body = norm.json(json.loads(text)) if text else None
    except json.JSONDecodeError:
        body = norm.text(text[:2000])
    seen = {h: headers.get(h) for h in HEADERS if headers.get(h) is not None}
    if seen.get("content-type"):
        seen["content-type"] = seen["content-type"].replace(" ", "").lower()
    if keep_request_id:
        seen["x-request-id"] = headers.get("x-request-id")
    else:
        rid = headers.get("x-request-id") or ""
        seen["x-request-id-shape"] = "uuid" if UUID.fullmatch(rid) else rid
    return {"status": status, "headers": seen, "body": body}


def compare(name, method, path, token=None, body=None, headers=None, raw=None):
    keep = bool(headers and "X-Request-Id" in headers)
    got = {s: observed(s, call(s, method, path, token, body, headers, raw), keep) for s in SERVICES}
    same = got["java"] == got["rust"]
    results.append((name, same))
    if not same:
        if name in ALLOWED:
            print(f"DIFF (allowed: {ALLOWED[name]}) {name}")
        else:
            failures.append(name)
            print(f"FAIL {name}\n  java: {json.dumps(got['java'])}\n  rust: {json.dumps(got['rust'])}")
    else:
        print(f"SAME {name}")
    return got


def card(order, number, **card_overrides):
    payload = {"number": number, "expiryMonth": 12, "expiryYear": 2035, "cvc": "987", "holderName": "Parity"}
    payload.update(card_overrides)
    return {"orderId": order, "card": payload}


def ids_of(service, path, token):
    """The real payment id behind a list response, per service."""
    return json.loads(call(service, "GET", path, token)[2])


def wait_healthy():
    for service in SERVICES:
        for _ in range(120):
            try:
                if call(service, "GET", "/actuator/health")[0] == 200:
                    break
            except OSError:
                pass
            time.sleep(0.5)
        else:
            sys.exit(f"{service} did not become healthy")


def pay(name, order, number, key, token=None, **extra):
    return compare(name, "POST", "/api/v1/payments", token or T["TOKEN_CLIENT"], card(order, number, **extra.get("card", {})),
                   {"Idempotency-Key": key, **extra.get("headers", {})})


def real_id(service, order):
    return ids_of(service, f"/api/v1/orders/{order}/payments", T["TOKEN_CLIENT"])[0]["id"]


def per_service(name, method, path_of, token, body=None):
    """Like compare, but the path holds a per-service payment id."""
    got = {}
    for service in SERVICES:
        got[service] = observed(service, call(service, method, path_of(service), token, body), False)
    same = got["java"] == got["rust"]
    results.append((name, same))
    print(("SAME " if same else "FAIL ") + name)
    if not same:
        failures.append(name)
        print(f"  java: {json.dumps(got['java'])}\n  rust: {json.dumps(got['rust'])}")


def psql(database, sql):
    out = subprocess.run(["docker", "exec", "payment-rs-check-db-1", "psql", "-U", "payment", "-d", database,
                          "-At", "-F", "|", "-c", sql], capture_output=True, text=True, check=True).stdout
    return out.strip().splitlines()


def compare_rows(name, sql):
    rows = {}
    for service in SERVICES:
        norm = Normalizer()
        rows[service] = [norm.text(r) for r in psql(service, sql)]
    same = rows["java"] == rows["rust"]
    results.append((name, same))
    print(("SAME " if same else "FAIL ") + name)
    if not same:
        failures.append(name)
        for service in SERVICES:
            print(f"  {service}:\n    " + "\n    ".join(rows[service]))


def main():
    wait_healthy()
    C, A = T["TOKEN_CLIENT"], T["TOKEN_ADMIN"]
    # --- public endpoints, actuator ---
    compare("health", "GET", "/actuator/health")
    compare("health as application/json", "GET", "/actuator/health", headers={"Accept": "application/json"})
    compare("liveness", "GET", "/actuator/health/liveness")
    compare("readiness", "GET", "/actuator/health/readiness")
    compare("health component hidden", "GET", "/actuator/health/db")
    compare("actuator root anonymous", "GET", "/actuator")
    compare("actuator info anonymous", "GET", "/actuator/info")
    compare("api-docs with forwarded headers", "GET", "/v3/api-docs",
            headers={"Host": "awesome.byst.re", "X-Forwarded-Proto": "https", "X-Forwarded-Port": "443"})
    compare("api-docs yaml", "GET", "/v3/api-docs.yaml", headers={"Host": "localhost:8081"})
    compare("api-docs swagger-config", "GET", "/v3/api-docs/swagger-config")
    # --- authentication ---
    compare("no token", "GET", "/api/v1/admin/payments")
    for token in ["TOKEN_EXPIRED", "TOKEN_NBF_FUTURE", "TOKEN_NO_SUB", "TOKEN_NO_AUTH", "TOKEN_EMPTY_AUTH",
                  "TOKEN_UNKNOWN_KID", "TOKEN_NO_KID", "TOKEN_HMAC", "TOKEN_NONE"]:
        compare(f"token {token}", "GET", "/api/v1/admin/payments", T[token])
    compare("tampered token", "GET", "/api/v1/admin/payments", A + "x")
    compare("empty bearer", "GET", "/api/v1/admin/payments", headers={"Authorization": "Bearer "})
    compare("lower-case bearer is anonymous", "GET", "/api/v1/admin/payments", headers={"Authorization": "bearer " + A})
    compare("invalid token on a public path", "GET", "/actuator/health", "garbage")
    compare("token without exp", "GET", "/api/v1/admin/payments?status=REFUNDED", T["TOKEN_NO_EXP"])
    compare("string roles", "GET", "/api/v1/orders/404/payments", T["TOKEN_STRING_ROLES"])
    compare("doctor role", "GET", "/api/v1/payments/00000000-0000-0000-0000-000000000000", T["TOKEN_DOCTOR"])
    compare("doctor role, invalid body first", "POST", "/api/v1/payments", T["TOKEN_DOCTOR"], {})
    compare("client on admin list", "GET", "/api/v1/admin/payments", C)
    # --- routing and request errors ---
    compare("unknown path authenticated", "GET", "/nope", C)
    compare("unknown path anonymous", "GET", "/nope")
    compare("inbound refund endpoint is gone", "POST", "/internal/v1/payments/refunds", None, {})
    compare("wrong method", "DELETE", "/api/v1/payments/abc", C)
    compare("bad uuid", "GET", "/api/v1/payments/abc", C)
    compare("short uuid form", "GET", "/api/v1/payments/1-2-3-4-5", C)
    compare("bad order id", "GET", "/api/v1/orders/x/payments", C)
    compare("no body", "POST", "/api/v1/payments", C)
    compare("text/plain body", "POST", "/api/v1/payments", C, headers={"Content-Type": "text/plain"}, raw=b"x")
    compare("body without content type", "POST", "/api/v1/payments", C, raw=b"{}")
    compare("empty object", "POST", "/api/v1/payments", C, {})
    compare("array body", "POST", "/api/v1/payments", C, [])
    compare("null body", "POST", "/api/v1/payments", C, raw=b"null", headers={"Content-Type": "application/json"})
    compare("truncated json", "POST", "/api/v1/payments", C, raw=b'{"orderId":1,', headers={"Content-Type": "application/json"})
    compare("field errors", "POST", "/api/v1/payments", C,
            {"orderId": 0, "card": {"number": "12", "expiryMonth": 13, "expiryYear": 99, "cvc": "12a", "holderName": " "}},
            {"Idempotency-Key": "parity-key-0000"})
    compare("blank card number", "POST", "/api/v1/payments", C, card(101, ""), {"Idempotency-Key": "parity-key-0000"})
    compare("long holder name", "POST", "/api/v1/payments", C, card(101, "4242424242424242", holderName="x" * 101))
    compare("orderId as text", "POST", "/api/v1/payments", C, {"orderId": "abc"})
    compare("boolean month", "POST", "/api/v1/payments", C, card(101, "4242424242424242", expiryMonth=True))
    compare("card as string", "POST", "/api/v1/payments", C, {"orderId": 1, "card": "x"})
    compare("missing idempotency key", "POST", "/api/v1/payments", C, card(101, "4242424242424242"))
    compare("short idempotency key", "POST", "/api/v1/payments", C, card(101, "4242424242424242"), {"Idempotency-Key": "short"})
    compare("admin unknown status", "GET", "/api/v1/admin/payments?status=LOST", A)
    compare("admin lower-case status", "GET", "/api/v1/admin/payments?status=captured", A)
    compare("admin bad page", "GET", "/api/v1/admin/payments?page=x", A)
    compare("admin repeated page", "GET", "/api/v1/admin/payments?page=1&page=2", A)
    # --- payments ---
    pay("visa captured", 101, "4242 4242 4242 4242", "parity-key-0101", headers={"X-Request-Id": "parity-req-101"})
    pay("replay", 101, "4242424242424242", "parity-key-0101")
    pay("key reused with another card", 101, "5555 5555 5555 4444", "parity-key-0101")
    pay("order already paid", 101, "5555 5555 5555 4444", "parity-key-0102")
    pay("luhn invalid", 102, "4242 4242 4242 4241", "parity-key-0102")
    pay("expired card", 102, "4242 4242 4242 4242", "parity-key-0103", card={"expiryMonth": 1, "expiryYear": 2020})
    pay("declined", 102, "4000 0000 0000 0002", "parity-key-0104")
    pay("insufficient funds", 102, "4000 0000 0000 9995", "parity-key-0105")
    pay("mastercard after failures", 102, "5555-5555-5555-4444", "parity-key-0106")
    pay("3-D Secure challenge", 103, "4000 0000 0000 3220", "parity-key-0107")
    pay("challenge blocks a second card", 103, "4242 4242 4242 4242", "parity-key-0108")
    pay("processing card", 104, "4000 0000 0000 0077", "parity-key-0109")
    pay("timeout card", 105, "4000 0000 0000 0119", "parity-key-0110")
    pay("reservation expired", 106, "4242 4242 4242 4242", "parity-key-0111")
    pay("cancelled order", 107, "4242 4242 4242 4242", "parity-key-0112")
    pay("total without amountDue, rounded", 108, "378282246310005", "parity-key-0113")
    pay("another user's order", 109, "4242 4242 4242 4242", "parity-key-0114")
    pay("nothing to pay", 110, "4242 4242 4242 4242", "parity-key-0115")
    pay("amountDue rounded half up", 111, "4000 0000 0000 0259", "parity-key-0116")
    pay("unknown order", 404, "4242 4242 4242 4242", "parity-key-0117")
    pay("backend failing", 500, "4242 4242 4242 4242", "parity-key-0118")
    pay("coerced scalars", 112, "4242424242424242", "parity-key-0119", card={"cvc": 987, "expiryMonth": "12", "expiryYear": 2035.7})
    pay("admin pays for a client", 113, "4242 4242 4242 4242", "parity-key-0120", token=A)
    pay("capture refused with 409", 120, "4242 4242 4242 4242", "parity-key-0121")
    pay("capture rejected with 422", 121, "4242 4242 4242 4242", "parity-key-0122")
    pay("result delivery fails with 503", 122, "4242 4242 4242 4242", "parity-key-0123")
    # --- 3-D Secure ---
    def challenge(service):
        return real_id(service, 103)
    per_service("3ds missing code", "POST", lambda s: f"/api/v1/payments/{challenge(s)}/3ds", C, {})
    per_service("3ds by another user", "POST", lambda s: f"/api/v1/payments/{challenge(s)}/3ds", T["TOKEN_OTHER"], {"code": "123456"})
    per_service("3ds approved", "POST", lambda s: f"/api/v1/payments/{challenge(s)}/3ds", C, {"code": "123456"})
    per_service("3ds answered twice", "POST", lambda s: f"/api/v1/payments/{challenge(s)}/3ds", C, {"code": "123456"})
    compare("3ds unknown payment", "POST", "/api/v1/payments/00000000-0000-0000-0000-000000000001/3ds", C, {"code": "1"})
    # --- reads after the asynchronous work ---
    time.sleep(6)  # settlement delay PT2S + interval PT1S, retries every PT2S
    subprocess.run(["docker", "exec", "payment-rs-check-backend-1", "touch", "/tmp/publish-refund"], check=True)
    time.sleep(4)  # feed poll every PT1S
    for order in [101, 102, 103, 104, 105, 108, 111, 112, 113, 120, 121, 122]:
        compare(f"payments of order {order}", "GET", f"/api/v1/orders/{order}/payments", C)
    compare("payments of another user's order", "GET", "/api/v1/orders/109/payments", C)
    compare("payments of an unknown order", "GET", "/api/v1/orders/404/payments", C)
    per_service("get payment", "GET", lambda s: f"/api/v1/payments/{real_id(s, 101)}", C)
    per_service("get another user's payment", "GET", lambda s: f"/api/v1/payments/{real_id(s, 101)}", T["TOKEN_OTHER"])
    compare("admin list", "GET", "/api/v1/admin/payments", A)
    compare("admin list paged and filtered", "GET", "/api/v1/admin/payments?status=CAPTURED&size=2&page=1", A)
    compare("admin list clamped", "GET", "/api/v1/admin/payments?page=-3&size=1000", A)
    # --- database ---
    compare_rows("flyway history", "SELECT installed_rank, version, description, type, script, checksum, success FROM payment.flyway_schema_history ORDER BY 1")
    compare_rows("schema columns", "SELECT table_name, column_name, data_type, character_maximum_length, numeric_precision, numeric_scale, is_nullable, column_default FROM information_schema.columns WHERE table_schema = 'payment' ORDER BY 1, 2")
    compare_rows("indexes and constraints", "SELECT indexname, indexdef FROM pg_indexes WHERE schemaname = 'payment' ORDER BY 1")
    compare_rows("payments", "SELECT order_id, username, status, amount, refunded_amount, currency, card_brand, card_last4, failure_code, failure_message, settlement, settle_at IS NOT NULL, correlation_request_id, traceparent IS NOT NULL, version FROM payment.payments ORDER BY order_id, created_at")
    compare_rows("outbox", "SELECT order_id, payload, attempts, sent_at IS NOT NULL, last_error, correlation_request_id FROM payment.payment_outbox ORDER BY order_id, id")
    compare_rows("refunds", "SELECT request_id, order_id, amount, reason, payment_status, correlation_request_id, trace_id FROM payment.refunds ORDER BY request_id")
    compare_rows("processed events and cursor", "SELECT event_id::text FROM payment.processed_events UNION ALL SELECT consumer || ':' || last_sequence FROM payment.event_cursors ORDER BY 1")
    compare_rows("idempotency keys", "SELECT username, idempotency_key, request_hash FROM payment.payment_idempotency_keys ORDER BY 2")
    # --- metrics ---
    for service in SERVICES:
        text = call(service, "GET", "/actuator/prometheus")[2]
        lines = [l for l in text.splitlines() if l.startswith("payment_outbox")]
        results.append((f"outbox metrics {service}", True))
        print(f"INFO {service} " + "; ".join(lines))
    same = sum(1 for _, ok in results if ok)
    print(f"\n{same}/{len(results)} comparisons identical, {len(failures)} unexpected differences")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
