;; nuomi editor plugin example: protocol echo (ADR-0032 R4-6).
;;
;; Exports the three required symbols:
;;   memory / alloc(len) -> ptr / hook(ptr, len) -> (out_ptr, out_len)
;;
;; Behavior: copy the host JSON (hook + payload) in place and return the same
;; pointer — the host reads back exactly the frame it sent, i.e. "no
;; transform". Real plugins parse the frame and emit different JSON.
(module
  ;; Page 0 = working memory; page 1 = input buffer (alloc returns 65536,
  ;; the page-1 boundary — must stay inside the declared memory).
  (memory (export "memory") 2)

  (func (export "alloc") (param $len i32) (result i32)
    i32.const 65536)

  ;; Copy the input frame in place and hand the same span back.
  (func (export "hook") (param $ptr i32) (param $len i32) (result i32 i32)
    (local $i i32)
    (block $done
      (loop $copy
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (i32.store8
          (i32.add (local.get $ptr) (local.get $i))
          (i32.load8_u (i32.add (local.get $ptr) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (local.get $ptr)
    (local.get $len))
)
