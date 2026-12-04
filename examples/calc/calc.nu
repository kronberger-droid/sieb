#!/usr/bin/env nu 

def main [arg?: string] {
  let retv = $env.ROFI_RETV? | default "0"
  print $"\u{0}message\u{1f}retv=($retv) arg=($arg | default '<none>')"
}
