(component
  (import "wasi:filesystem/types" (func $open (param "path" string) (result (result u32 (error string)))))
  (core module $m
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 1024))
    (func $cabi_realloc (export "cabi_realloc")
      (param $old i32) (param $old_size i32) (param $align i32) (param $new_size i32)
      (result i32)
      (local $ptr i32)
      (if (i32.eqz (local.get $new_size))
        (then (return (local.get $old))))
      (local.set $ptr
        (i32.and
          (i32.add (global.get $bump) (i32.sub (local.get $align) (i32.const 1)))
          (i32.sub (i32.const 0) (local.get $align))))
      (global.set $bump (i32.add (local.get $ptr) (local.get $new_size)))
      (block $done
        (loop $grow
          (if (i32.le_u (global.get $bump)
                (i32.mul (memory.size) (i32.const 65536)))
            (then (br $done)))
          (if (i32.eqz (memory.grow (i32.const 1)))
            (then (br $done)))
          (br $grow)))
      (if (i32.and (i32.ne (local.get $old) (i32.const 0))
            (i32.ne (local.get $old_size) (i32.const 0)))
        (then
          (memory.copy (local.get $ptr) (local.get $old)
            (if (result i32) (i32.lt_u (local.get $old_size) (local.get $new_size))
              (then (local.get $old_size))
              (else (local.get $new_size))))))
      (local.get $ptr))
    (func (export "invoke")
      (param $np i32) (param $nl i32) (param $ap i32) (param $al i32)
      (result i32)
      (local $out i32) (local $ret i32)
      (local.set $out
        (call $cabi_realloc (i32.const 0) (i32.const 0) (i32.const 1) (local.get $al)))
      (memory.copy (local.get $out) (local.get $ap) (local.get $al))
      (local.set $ret
        (call $cabi_realloc (i32.const 0) (i32.const 0) (i32.const 4) (i32.const 12)))
      (i32.store (local.get $ret) (i32.const 0))
      (i32.store (i32.add (local.get $ret) (i32.const 4)) (local.get $out))
      (i32.store (i32.add (local.get $ret) (i32.const 8)) (local.get $al))
      (local.get $ret))

  )
  (core instance $i (instantiate $m))
  (alias core export $i "memory" (core memory $mem))
  (alias core export $i "cabi_realloc" (core func $realloc))
  (alias core export $i "invoke" (core func $invoke))
  (func (export "invoke") (param "name" string) (param "args" string) (result (result string (error string)))
    (canon lift (core func $invoke) (memory $mem) (realloc $realloc))))