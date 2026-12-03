# Fictional example release notes

This invented example exercises nested list paragraphs and fenced code blocks.
It does not describe another project's source or implementation.

1. `examples/matcher.go`

   ◦ Previously accepted only named-field comparisons:
   ```
   item.field != "example"
   ```
   ◦ Now also accepts whole-value comparisons:
   ```
   item != "example"
   ```
   ◦ `Matcher.Accepts` receives a value without requiring a particular shape.

2. `examples/predicate.go`

   ◦ Changes `ExamplePredicate` from:
   ```
   func(map[string]any) bool
   ```
   to:
   ```
   func(any) bool
   ```

3. `examples/collection.go`

   ◦ Previously skipped values before applying the example predicate.  
   ◦ Now evaluates each value in the fictional collection.
