/*
 * Динамический TLS для libmonoserver.so, загруженной своим ELF-загрузчиком
 * (rust/tizen40/ElfLoader.cs) на Tizen 4/5. Загрузчик не умеет статический TLS
 * glibc, поэтому __tls_get_addr из библиотеки ведёт сюда: у каждого потока
 * свой блок по pthread_key, шаблон (PT_TLS) и размер передаёт загрузчик.
 *
 * Файл компилируется БЕЗ TLS (-fno-stack-protector и никаких _Thread_local):
 * если в .so появится PT_TLS или R_ARM_TLS_*, загрузчик её не возьмёт.
 */
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>

struct tls_index {
    uintptr_t ti_module;
    uintptr_t ti_offset;
};

static pthread_key_t tls_key;
static int tls_key_ready;
static const char *tls_template;
static size_t tls_file_size;
static size_t tls_size;
static size_t tls_align = 1;
static uintptr_t tls_module;

/* Вызывается загрузчиком после размещения библиотеки и до её init_array.
   template — первые file_size байт шаблона PT_TLS; участок size - file_size
   (tbss) в шаблоне не лежит и обязан быть нулевым. */
void ms_tls_init(const void *template, size_t file_size, size_t size,
                 size_t align, uintptr_t module)
{
    tls_template = (const char *)template;
    tls_file_size = file_size;
    tls_size = size;
    tls_align = align ? align : 1;
    tls_module = module;
    if (!tls_key_ready) {
        /* Деструктора нет: блок живёт до конца процесса, как и модуль. */
        if (pthread_key_create(&tls_key, 0) == 0) {
            tls_key_ready = 1;
        }
    }
}

static void *tls_allocate(void)
{
    size_t size = tls_size ? tls_size : 1;
    size_t total = size + tls_align;
    void *raw = mmap(0, total, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (raw == MAP_FAILED) {
        return 0;
    }
    uintptr_t p = ((uintptr_t)raw + tls_align - 1) & ~(uintptr_t)(tls_align - 1);
    if (tls_template && tls_file_size) {
        memcpy((void *)p, tls_template, tls_file_size);
    }
    return (void *)p;
}

void *__tls_get_addr(struct tls_index *ti)
{
    if (!ti || !tls_key_ready || ti->ti_module != tls_module) {
        return 0;
    }
    void *block = pthread_getspecific(tls_key);
    if (!block) {
        block = tls_allocate();
        if (!block) {
            return 0;
        }
        pthread_setspecific(tls_key, block);
    }
    return (char *)block + ti->ti_offset;
}
