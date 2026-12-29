# `JSON_KEYS`

## Description

Returns an array of member names from a JSON object.

## Syntax

```sql
JSON_KEYS(json_doc [, path])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `json_doc` | Yes | JSON document or valid JSON text | The json document to process |
| `path` | No | string | JSON path relative to the document root (`$`). |

## Return Value

Returns a JSON array of the member names of the selected object. A non-object or unmatched path returns SQL NULL; SQL NULL document/path also returns NULL. Keys are not values or recursive descendant names.

## Examples

```sql
SELECT JSON_KEYS('{"a":1,"b":2}');
```

Result: ["a", "b"]

## Notes

- An empty object returns `[]`. Keys follow JSONB order by UTF-8 byte
  length, then byte value. A path cannot contain a wildcard, recursive
  descent or an array range. An object has no implicit array element at
  index zero for this function.
- Native JSON columns supply the key bytes directly. A nested object
  remains borrowed while the result array is built.
- See [JSON values and paths](README.md#json-values-and-paths) for conversion, path support and invalid-input diagnostics.

## Related Functions

[`JSON_EXTRACT`](json_extract.md), [`JSON_VALUE`](json_value.md), [`JSON_LENGTH`](json_length.md), [`JSON_DEPTH`](json_depth.md).
