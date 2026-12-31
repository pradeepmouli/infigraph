; CMake entity extraction queries

; The first argument names a function or macro (anchored: the rest are its
; parameters).

; Function definitions
(function_def
  (function_command
    (argument_list
      . (argument) @func.name))) @func.def

; Macro definitions
(macro_def
  (macro_command
    (argument_list
      . (argument) @func.name))) @func.def
