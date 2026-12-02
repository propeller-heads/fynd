---
description: Specifications to interact with Fynd server
icon: plug
---

# API Specifications

To try the API in your browser, use Swagger UI:

* Hosted API: [fynd-api.propellerheads.xyz/docs/hosted/](https://fynd-api.propellerheads.xyz/docs/hosted/). Click **Authorize** and paste your API key.
* Self-hosted instance: `/docs/` on your server, for example `http://localhost:3000/docs/`.



{% openapi-operation spec="fynd" path="/v1/health" method="get" %}
[OpenAPI fynd](https://4401d86825a13bf607936cc3a9f3897a.r2.cloudflarestorage.com/gitbook-x-prod-openapi/raw/b8f6036d23e77d61747369f1946e4d870a9d5875633ba1365abf7fb8073001cb.json?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Content-Sha256=UNSIGNED-PAYLOAD&X-Amz-Credential=dce48141f43c0191a2ad043a6888781c%2F20260214%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20260214T143635Z&X-Amz-Expires=172800&X-Amz-Signature=e5f0349316ea5deb9af3069615eeb7ce1b1acd1a9c40d1579e24060ddf24f45e&X-Amz-SignedHeaders=host&x-amz-checksum-mode=ENABLED&x-id=GetObject)
{% endopenapi-operation %}

{% openapi-operation spec="fynd" path="/v1/quote" method="post" %}
[OpenAPI fynd](https://4401d86825a13bf607936cc3a9f3897a.r2.cloudflarestorage.com/gitbook-x-prod-openapi/raw/b8f6036d23e77d61747369f1946e4d870a9d5875633ba1365abf7fb8073001cb.json?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Content-Sha256=UNSIGNED-PAYLOAD&X-Amz-Credential=dce48141f43c0191a2ad043a6888781c%2F20260214%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20260214T143635Z&X-Amz-Expires=172800&X-Amz-Signature=e5f0349316ea5deb9af3069615eeb7ce1b1acd1a9c40d1579e24060ddf24f45e&X-Amz-SignedHeaders=host&x-amz-checksum-mode=ENABLED&x-id=GetObject)
{% endopenapi-operation %}

{% openapi-operation spec="fynd" path="/v1/info" method="get" %}
[OpenAPI fynd](https://4401d86825a13bf607936cc3a9f3897a.r2.cloudflarestorage.com/gitbook-x-prod-openapi/raw/b8f6036d23e77d61747369f1946e4d870a9d5875633ba1365abf7fb8073001cb.json?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Content-Sha256=UNSIGNED-PAYLOAD&X-Amz-Credential=dce48141f43c0191a2ad043a6888781c%2F20260214%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20260214T143635Z&X-Amz-Expires=172800&X-Amz-Signature=e5f0349316ea5deb9af3069615eeb7ce1b1acd1a9c40d1579e24060ddf24f45e&X-Amz-SignedHeaders=host&x-amz-checksum-mode=ENABLED&x-id=GetObject)
{% endopenapi-operation %}

{% openapi-schemas spec="fynd" schemas="BlockInfo,ClientFeeParams,EncodingOptions,ErrorResponse,FeeBreakdown,HealthStatus,InstanceInfo,Order,OrderSide,OrderQuote,PermitDetails,PermitSingle,PriceGuardConfig,Route,Quote,QuoteOptions,QuoteRequest,QuoteStatus,Swap,Transaction,UserTransferType" grouped="true" %}
[OpenAPI fynd](https://4401d86825a13bf607936cc3a9f3897a.r2.cloudflarestorage.com/gitbook-x-prod-openapi/raw/b8f6036d23e77d61747369f1946e4d870a9d5875633ba1365abf7fb8073001cb.json?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Content-Sha256=UNSIGNED-PAYLOAD&X-Amz-Credential=dce48141f43c0191a2ad043a6888781c%2F20260214%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20260214T143635Z&X-Amz-Expires=172800&X-Amz-Signature=e5f0349316ea5deb9af3069615eeb7ce1b1acd1a9c40d1579e24060ddf24f45e&X-Amz-SignedHeaders=host&x-amz-checksum-mode=ENABLED&x-id=GetObject)
{% endopenapi-schemas %}
