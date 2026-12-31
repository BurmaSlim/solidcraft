//! A link (`links`) keeps its design's own number user parameters as it last read them, each as text in its own unit
//! (`parameter_source_values`), from the bytes `parameter_source_sha256` names, so the Browser can show a linked component whose file holds
//! other values than its link passes. An older design has no such key and its links' values are not known until Update Links reads the
//! files again. The last release warns about the newer format number, opens the design and keeps the key it can't read.
