#!/bin/sh
# One HTTP exchange per connection (busybox nc -lk -e): a deterministic stand-in for the
# backend's internal API, shared by the Java and the Rust service in the parity check.
read -r method path _
length=0
signature=""
token=""
request_id=""
traceparent=""
while IFS= read -r line; do
  line=$(printf '%s' "$line" | tr -d '\r')
  [ -z "$line" ] && break
  case "$line" in
    [Cc]ontent-[Ll]ength:*) length=${line#*: } ;;
    [Xx]-[Pp]ayment-[Ss]ignature:*) signature=${line#*: } ;;
    [Xx]-[Ss]ervice-[Tt]oken:*) token=${line#*: } ;;
    [Xx]-[Rr]equest-[Ii]d:*) request_id=${line#*: } ;;
    [Tt]raceparent:*) traceparent=${line#*: } ;;
  esac
done
body=""
if [ "$path" = /v1/traces ]; then
  [ "$length" -gt 0 ] && head -c "$length" > /dev/null
  printf 'OTLP %s\n' "$length" >> /tmp/requests.log
  printf 'HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n'
  exit 0
fi
[ "$length" -gt 0 ] && body=$(head -c "$length")
status="200 OK"
order() { # id owner status total amountDue(or -) expires
  if [ "$5" = - ]; then due=""; else due=",\"amountDue\":$5"; fi
  printf '{"id":%s,"username":"%s","status":"%s","totalAmount":%s%s,"reservationExpiresAt":"%s","items":[]}' \
    "$1" "$2" "$3" "$4" "$due" "$6"
}
case "$method $path" in
  "GET /internal/v1/jwks.json") response=$(cat /srv/jwks.json) ;;
  "GET /internal/v1/orders/"*)
    id=${path##*/}
    future="2099-01-01T00:00:00.123Z"
    case "$id" in
      404) status="404 Not Found"; response='{"message":"Order not found"}' ;;
      500) status="500 Internal Server Error"; response='{"message":"boom"}' ;;
      106) response=$(order "$id" parity-client PENDING 42.50 42.50 2020-01-01T00:00:00.000Z) ;;
      107) response=$(order "$id" parity-client CANCELLED 42.50 42.50 "$future") ;;
      108) response=$(order "$id" parity-client PENDING 19.995 - "$future") ;;
      109) response=$(order "$id" other-client PENDING 42.50 42.50 "$future") ;;
      110) response=$(order "$id" parity-client PENDING 42.50 0 "$future") ;;
      111) response=$(order "$id" parity-client PENDING 30.00 10.005 "$future") ;;
      *) response=$(order "$id" parity-client PENDING 42.50 42.50 "$future") ;;
    esac ;;
  "GET /internal/v1/events?"*)
    printf 'FEED %s|%s\n' "$path" "$token" >> /tmp/requests.log
    after=$(printf '%s' "$path" | sed -n 's/.*[?&]after=\([0-9]*\).*/\1/p')
    if [ "${after:-0}" = 0 ] && [ -f /tmp/publish-refund ]; then
      response='{"events":[{"sequence":1,"id":"00000000-0000-0000-0000-0000000000e1","type":"card-refund.requested","occurredAt":"2026-11-10T12:00:00Z","orderId":101,"username":"parity-client","data":{"requestId":"00000000-0000-0000-0000-00000000a001","orderId":101,"amount":12.5,"reason":"parity"},"requestId":"parity-cancel-1","traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331"},{"sequence":2,"id":"00000000-0000-0000-0000-0000000000e2","type":"card-refund.requested","occurredAt":"2026-11-10T12:00:01Z","orderId":101,"data":{"orderId":101}}],"nextCursor":5,"hasMore":false}'
    else
      response=$(printf '{"events":[],"nextCursor":%s,"hasMore":false}' "${after:-0}")
    fi ;;
  "POST /internal/v1/orders/"*/payment)
    id=${path#/internal/v1/orders/}
    id=${id%/payment}
    printf 'RESULT %s|%s|%s|%s\n' "$id" "$token" "$signature" "$body" >> /tmp/requests.log
    case "$id" in
      120) status="409 Conflict"; response='{"message":"Order is not payable"}' ;;
      121) status="422 Unprocessable Entity"; response='{"message":"Amount does not match the amount due"}' ;;
      122) status="503 Service Unavailable"; response='{"message":"down"}' ;;
      *) response=$(printf '{"orderId":%s,"orderStatus":"PAID"}' "$id") ;;
    esac ;;
  *) status="404 Not Found"; response='{"message":"Not found"}' ;;
esac
printf 'CORR %s %s|%s|%s\n' "$method" "$path" "$request_id" "$traceparent" >> /tmp/requests.log
printf 'HTTP/1.1 %s\r\nContent-Type: application/json\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' \
  "$status" "${#response}" "$response"
