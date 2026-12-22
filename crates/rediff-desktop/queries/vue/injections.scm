; Vue single-file-component injections: the blocks and interpolations
; whose content is another language. Restated from the nvim-treesitter
; Vue/HTML injection queries, which lean on `#lua-match?` and
; `#not-lua-match?` — predicates the tree-sitter runtime behind the
; component highlighter does not evaluate, so a pattern carrying one
; would match every element rather than only the guarded ones. The same
; guards are stated here with `#not-match?`, which the runtime does
; enforce, over the start tag's own text.

; <script> and <script setup> with no lang/type attribute: JavaScript.
((script_element
  (start_tag) @_start
  (raw_text) @injection.content)
  (#not-match? @_start "(lang|type)\\s*=")
  (#set! injection.language "javascript"))

; <script lang="js">: JavaScript.
((script_element
  (start_tag
    (attribute
      (attribute_name) @_lang
      (#eq? @_lang "lang")
      (quoted_attribute_value
        (attribute_value) @_value)))
  (raw_text) @injection.content)
  (#eq? @_value "js")
  (#set! injection.language "javascript"))

; <script lang="ts">: TypeScript.
((script_element
  (start_tag
    (attribute
      (attribute_name) @_lang
      (#eq? @_lang "lang")
      (quoted_attribute_value
        (attribute_value) @_value)))
  (raw_text) @injection.content)
  (#eq? @_value "ts")
  (#set! injection.language "typescript"))

; <style> with no lang/type attribute: CSS.
((style_element
  (start_tag) @_start
  (raw_text) @injection.content)
  (#not-match? @_start "(lang|type)\\s*=")
  (#set! injection.language "css"))

; <style lang="..."> in a preprocessor dialect: CSS — the registry
; resolves `scss` to the same grammar every dialect here shares.
((style_element
  (start_tag
    (attribute
      (attribute_name) @_lang
      (#eq? @_lang "lang")
      (quoted_attribute_value
        (attribute_value) @_value)))
  (raw_text) @injection.content)
  (#any-of? @_value "css" "scss" "sass" "less")
  (#set! injection.language "scss"))

; {{ interpolation }}: an expression, TypeScript.
((interpolation
  (raw_text) @injection.content)
  (#set! injection.language "typescript"))

; Directive values — v-if="ok", @click="handle", :prop="expr":
; expressions, TypeScript.
(directive_attribute
  (quoted_attribute_value
    (attribute_value) @injection.content
    (#set! injection.language "typescript")))
