FROM python:3.12-slim

COPY sdk/python /opt/flame-sdk
RUN python -m pip install --no-cache-dir /opt/flame-sdk
COPY ci/storage/src/mount_service.py /opt/flame-storage/mount_service.py
