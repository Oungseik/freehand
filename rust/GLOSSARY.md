# Freehand terms

A session holds the working directory, settings and editable conversation across runs.
A user message can take many turns. A turn means one model response and all its tool calls.
An item is one provider-native JSON object. The transcript holds the items the model can
edit. A meter records usage. A snapshot records working files before a message.
