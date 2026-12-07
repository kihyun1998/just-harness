The refactoring standard: one line per choice, its reason and the issue it came from. `check-it`'s refactoring reviewer reads it; `ask-it` adds a line only where the person keeps it.

- Code repeated in two tools or modules becomes one function when a change adds or edits a copy: a rule changed in one copy and not the other is what it prevents (#23, #31).
- A restructuring that changes no behaviour and reaches code outside the change is left out of that change (#23, #29).
- A test that failed before its fix stays a test of its own, though it repeats an older test's setup: its failure names its cause (#29, #31).
- How to use a tool is written once, beside the tool; other docs point there rather than repeat it: two copies drift apart (#18).
