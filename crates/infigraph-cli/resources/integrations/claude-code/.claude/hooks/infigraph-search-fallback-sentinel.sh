#!/usr/bin/env bash
# PostToolUse hook: writes fallback sentinel when infigraph search returns no results.
# Allows Grep/Glob/Read enforcement to pass as fallback.

input=$(cat)
tool=$(echo "$input" | jq -r '.tool_name // empty')
cwd=$(echo "$input" | jq -r '.cwd // empty')

[ -d "$cwd/.infigraph" ] || exit 0

case "$tool" in
  mcp__infigraph__search|mcp__infigraph__search_code|mcp__infigraph__search_symbols|mcp__infigraph__list_files)
    # An MCP result arrives as content blocks; a string is taken too, since
    # the hook contract leaves the shape to the tool.
    output=$(echo "$input" | jq -r '.tool_response
      | if type == "string" then .
        elif type == "array" then .[].text? // empty
        elif type == "object" then .content[]?.text? // empty
        else empty end')
    # The tools' own "found nothing" lines, anchored to the line start: a count
    # that ends in 0, or source text quoting one of these, is not one.
    if printf '%s\n' "$output" | grep -qE "^(Search: .* \(0 symbol results, 0 text matches\)|No results for '|No matches for '|No files (indexed|match))"; then
      mkdir -p "$cwd/.infigraph" 2>/dev/null
      echo "$(date +%s)" > "$cwd/.infigraph/.search-fallback-allowed"
    fi
    ;;
esac

exit 0
