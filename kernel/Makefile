# RAGEFS kernel module — build with `make` (uses the running kernel's headers)
# or `make KDIR=/path/to/kernel/build`.

obj-m := ragefs.o
ragefs-y := super.o journal.o inode.o dir.o

KDIR ?= /lib/modules/$(shell uname -r)/build
PWD  := $(shell pwd)

all:
	$(MAKE) -C $(KDIR) M=$(PWD) modules

clean:
	$(MAKE) -C $(KDIR) M=$(PWD) clean

.PHONY: all clean
