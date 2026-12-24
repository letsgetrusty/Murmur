# Vocabulary-prompt empty decode regression

Synthetic speech (macOS Daniel voice, low-passed with added noise, cut at 7 s;
not a user recording). On small.en, decoding it with a 60-word vocabulary prompt
returned only "-", which cleanup strips to nothing. Without the prompt it decodes:

> Okay so I looked at the settings page. And I think the button should be a bit larger.

The app must retry without the prompt instead of losing the dictation.
